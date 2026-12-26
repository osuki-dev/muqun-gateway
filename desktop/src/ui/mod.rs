//! Muqun Desktop UI: rune-kit chrome and controls over the core's [`Update`]s.
//!
//! `UiState` is the main-thread model. [`apply_updates`](UiState::apply_updates) folds
//! every core update into it, each page sends [`Command`]s back, and [`view`] lays the
//! shell out from it.

pub(crate) mod activity_panel;
mod agent_marks;
mod agents;
pub(crate) mod art;
mod composer;
mod composer_row;
pub mod copy;
mod desktop_update;
mod download_panel;
mod dwindle;
mod echo;
pub(crate) mod file_lookup;
pub mod fx;
mod gateway_setup;
pub(crate) mod git_panel;
mod home;
pub mod i18n;
pub(crate) mod icons;
pub(crate) mod inbox;
pub mod keymap;
mod labels;
mod model_picker;
mod notifications;
pub(crate) mod orchestration;
mod package_activity;
pub mod pair_computer;
pub(crate) mod palette;
mod panes;
pub(crate) mod parts;
mod running;
mod search;
mod session_drafts;
mod session_lineage;
pub(crate) mod session_tree;
mod sessions;
pub(crate) mod settings;
mod shell;
mod shortcuts;
mod splash;
pub(crate) mod tasks;
mod terminal_branch;
pub(crate) mod terminal_panel;
#[cfg(test)]
mod test_state;
mod tiles;
mod timeline;
mod tray;
pub(crate) mod viewer;
mod voice;
mod welcome;
mod windows;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use muqun_gateway::agents::directories::DirectoryEntry;
use muqun_gateway::agents::{
    AgentDomainEvent, AgentProject, AgentSessionId, AgentSessionInfo, AgentSessionStatus,
    FormRequest, ModelRef, PermissionRequest,
};
use muqun_gateway::platform::discovery::AgentDiscoveryInfo;
use rune::{Cx, El, ImageCache, KeyEvent, TextEdit, Tx};
use rune_kit::diff::{parse, DiffState};
use rune_kit::shell::PaneState;
use rune_kit::Kit;

use crate::config::{ConfigEdit, DesktopConfig, Scheme};
use crate::hub::CatalogView;
use crate::hub::{PeerMention, SavedPermission, ShellRow, TaskRow, WorktreeRow};
use crate::model::commands::{self, Command, CommandSender};
use crate::model::compose::{BranchInfo, ComposerUpdate, FileHit, InboxItem, StagedFile};
use crate::model::inbox::{Inbox, UiAction, UiError, Update};
use crate::model::projects::DirInfo;
use crate::model::types::{DiffStat, SESSIONS_KEPT};
use crate::theme::color_scheme::ColorScheme;
use crate::theme::look::Look;
use crate::theme::service::{GalleryView, Job, ThemeUpdate};
use crate::theme::store::ThemeEntry;

pub use settings::SettingsTab;
pub use tray::words as tray_words;

/// How far the read of a session a Shepherd start was adopted into got
/// (`UiState::adoption_reads`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptionRead {
    /// Its first snapshot has not come yet.
    Read,
    /// The first came; the warm path's refresh of the same read may follow.
    Refresh,
}

/// What the main pane shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Home,
    Session,
    Inbox,
    Tasks,
    Mao,
    Settings,
}

/// Which session the standalone Git / Activity dock panels bind to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PanelTarget {
    /// Follow the currently focused tile / selected session.
    #[default]
    FollowFocused,
    /// Stay locked on one specific session even when hovering/focusing other tiles.
    Pinned(String),
}

/// Inline side drawer opened directly inside a session window / split tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileInlinePanel {
    Git,
    Activity,
}

/// Which composer a submit came from, so the right draft clears on success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Session,
    Start,
}

/// Severity level for bottom-right notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToastLevel {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

/// A transient notice (theme service answers, failed sends, errors).
#[derive(Debug, Clone)]
pub struct ToastItem {
    pub id: u64,
    pub level: ToastLevel,
    pub title: String,
    pub detail: Option<String>,
    pub created_at: std::time::Instant,
    pub target: Option<String>,
}

const MAX_TOASTS: usize = 5;
/// How often gaining window focus may ask for a connection check.
const CONNECTION_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// How many gallery themes the Themes tab lists before "Show more".
pub(crate) const GALLERY_PAGE: usize = 36;

/// A pane's grip or toggle was touched: the width may have changed and
/// [`UiState::persist_layout`] should look (set from the pane access
/// functions, read by the inbox pump).
static LAYOUT_DIRTY: AtomicBool = AtomicBool::new(false);
static HAS_TOASTS: AtomicBool = AtomicBool::new(false);

fn sidebar_pane(s: &mut UiState) -> &mut PaneState {
    LAYOUT_DIRTY.store(true, Ordering::Release);
    &mut s.sidebar
}

pub use parts::open_markdown_link;
pub use parts::pane::{Inspect, RowMenu};

fn right_pane(s: &mut UiState) -> &mut PaneState {
    LAYOUT_DIRTY.store(true, Ordering::Release);
    &mut s.right
}

fn terminal_pane(s: &mut UiState) -> &mut PaneState {
    LAYOUT_DIRTY.store(true, Ordering::Release);
    &mut s.term.pane
}

/// Window-space point where a context menu was opened.
#[derive(Debug, Clone, Copy)]
pub struct MenuPoint {
    pub x: f32,
    pub y: f32,
}

impl From<rune::PointerPress> for MenuPoint {
    fn from(p: rune::PointerPress) -> Self {
        Self { x: p.x, y: p.y }
    }
}

impl PartialEq for MenuPoint {
    fn eq(&self, other: &Self) -> bool {
        self.x.to_bits() == other.x.to_bits() && self.y.to_bits() == other.y.to_bits()
    }
}

impl Eq for MenuPoint {}

/// The one open dropdown (or row menu), if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenMenu {
    /// The session composer's model, effort, branch menus.
    Model,
    Effort,
    Branch,
    /// The Git panel's inline branch switcher dropdown.
    GitBranch,
    /// The Git / Activity panel's target session picker dropdown.
    PanelTargetPicker,
    /// The session composer's permission mode menu, and its overflow
    /// (what a narrow composer folds away).
    Mode,
    ComposerMore,
    /// The start page's model, mode and branch menus.
    StartModel,
    StartEffort,
    StartMode,
    StartBranch,
    /// The start page's other agents.
    StartAgents,
    /// The start page's target computer picker.
    StartComputer,
    /// The start page's folder picker.
    StartFolder,
    /// A session row's context menu (by `{computer}:{asid}`).
    Session {
        key: String,
        at: Option<MenuPoint>,
    },
    /// A project row's context menu (by project id / root).
    Project {
        id: String,
        at: Option<MenuPoint>,
    },
    /// A queued prompt chip above the composer (by inbox item id).
    Queued(String),
    /// The session header's overflow (rename, delete …).
    SessionMore,
    /// A split tile's menu (by tile index).
    Tile(usize),
    /// A dropdown on a Settings page (by its key).
    Setting(String),
    /// The sidebar's computer picker.
    ComputerPicker,
    /// The sidebar inventory scope. Search remains global.
    SidebarScope,
    PluginSelect(String),
    PluginTextSelection(String),
    WindowSurface(String),
    ViewerImageActions,
    /// The tasks page's computer filter picker.
    TasksComputerPicker,
    /// Settings → Agents Shepherd strong-pool / worker-pool add-entry searchable model pickers.
    MaoShepherdPoolAdd,
    MaoPoolAdd,
    /// Inline searchable model picker for an existing Shepherd / Worker pool row.
    MaoPoolRowModel {
        is_shepherd: bool,
        idx: usize,
    },
}

/// Pull/Merge Request summary matched to a session's checked-out branch.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedPrSummary {
    pub number: u64,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub draft: bool,
}

impl ResolvedPrSummary {
    pub fn from_row(pr: &crate::hub::GitPrRow) -> Self {
        Self {
            number: pr.number,
            url: pr.url.clone(),
            state: Some(pr.state.clone()),
            title: (!pr.title.is_empty()).then(|| pr.title.clone()),
            draft: pr.draft,
        }
    }
}

/// Standardized Git + worktree + PR state for a session's checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSessionGit {
    pub repo_root: Option<String>,
    pub repo_name: Option<String>,
    pub branch: Option<String>,
    pub sha: Option<String>,
    pub worktree: Option<String>,
    pub is_worktree: bool,
    pub upstream: Option<String>,
    pub ahead: i64,
    pub behind: i64,
    pub detached: bool,
    pub changed_files: usize,
    pub remote_url: Option<String>,
    pub host: Option<String>,
    pub pull_request: Option<ResolvedPrSummary>,
}

impl ResolvedSessionGit {
    /// Human-readable branch or detached HEAD label, appending `(wt)` when the
    /// session runs inside a linked worktree whose folder differs from the branch.
    pub fn display_branch(&self) -> String {
        let base = if let Some(ref b) = self.branch {
            b.clone()
        } else if let Some(ref sha) = self.sha {
            sha.chars().take(7).collect()
        } else {
            "HEAD".to_owned()
        };
        if self.is_worktree {
            match self.worktree.as_deref() {
                Some(wt) if !wt.is_empty() && !base.ends_with(wt) && wt != base => {
                    format!("{base} ({wt})")
                }
                _ => format!("{base} (wt)"),
            }
        } else {
            base
        }
    }
}

/// The view state of one open session: what the timeline and composer read.
/// The focused session's slot lives in [`UiState`]'s own fields (so the
/// composer keeps reading `s.draft` …); every other
/// open tile keeps its own here and swaps in when it takes focus.
#[derive(Default)]
///
/// Timelines are not in the slot: every open session's lives in
/// `UiState::timelines` by asid, focused or parked.
pub struct SessionSlot {
    pub draft: TextEdit,
    pub queue: Vec<InboxItem>,
    pub staged: Vec<StagedFile>,
    pub diff_stat: DiffStat,
    pub diff: Option<DiffState>,
    pub show_diff: bool,
    pub diff_active_file: usize,
    pub revert_staged: bool,
    pub catalog: Option<Arc<CatalogView>>,
    catalog_request: u64,
    pub descendants: Vec<AgentSessionInfo>,
    pub saved_permissions: Vec<SavedPermission>,
}

/// What kind of window or view is hosted in a split tile.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TileContent {
    /// Waiting for content to be picked into it.
    #[default]
    Empty,
    /// An AI agent chat session.
    Session(String),
    /// An embedded interactive terminal.
    Terminal,
    /// A git diff / working tree comparison view.
    #[allow(dead_code)]
    Diff(String),
    /// A generic custom or extension window.
    #[allow(dead_code)]
    Custom {
        id: String,
        kind: String,
        title: String,
    },
}

impl TileContent {
    pub fn is_empty(&self) -> bool {
        matches!(self, TileContent::Empty)
    }

    #[allow(dead_code)]
    pub fn is_session(&self) -> bool {
        matches!(self, TileContent::Session(_))
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, TileContent::Terminal)
    }

    #[allow(dead_code)]
    pub fn asid(&self) -> Option<&str> {
        match self {
            TileContent::Session(ref id) => Some(id),
            _ => None,
        }
    }

    pub fn to_persist_key(&self) -> Option<String> {
        match self {
            TileContent::Empty => None,
            TileContent::Session(id) => Some(id.clone()),
            TileContent::Terminal => Some("terminal".to_string()),
            TileContent::Diff(path) => Some(format!("diff:{path}")),
            TileContent::Custom { kind, .. } if kind == parts::detail::ID => None,
            TileContent::Custom { id, kind, .. } => Some(format!("custom:{kind}:{id}")),
        }
    }

    pub fn from_persist_key(key: &str) -> Self {
        if key == "terminal" {
            TileContent::Terminal
        } else if let Some(path) = key.strip_prefix("diff:") {
            TileContent::Diff(path.to_string())
        } else if let Some(rest) = key.strip_prefix("session:") {
            TileContent::Session(rest.to_string())
        } else if let Some(rest) = key.strip_prefix("custom:") {
            let mut parts = rest.splitn(2, ':');
            let kind = parts.next().unwrap_or("").to_string();
            let id = parts.next().unwrap_or("").to_string();
            TileContent::Custom {
                id,
                kind,
                title: "Window".to_string(),
            }
        } else {
            TileContent::Session(key.to_string())
        }
    }
}

/// One pane of the split session view.
#[derive(Default)]
pub struct Tile {
    pub content: TileContent,
    pub asid: Option<String>,
    /// Owning computer id (`"local"` or a remote `server_id`) for session tiles.
    pub computer: Option<String>,
    pub term_tab: Option<usize>,
    pub slot: SessionSlot,
    /// Whether this tile is popped out as a pinned floating overlay window (Omarchy `Super+O`).
    pub popped: bool,
    /// Shared right-dock tab owning this window, if parked outside the tile tree.
    pub dock_key: Option<String>,
    /// Custom floating geometry `[x, y, w, h]` when floating or popped out.
    pub floating_rect: Option<[f32; 4]>,
    /// Inline Git / Activity side drawer opened inside this tile.
    pub inline_panel: Option<TileInlinePanel>,
}

impl Tile {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn session(asid: impl Into<String>) -> Self {
        let asid = asid.into();
        Self {
            content: TileContent::Session(asid.clone()),
            asid: Some(asid),
            ..Self::default()
        }
    }

    pub fn session_on(computer: impl Into<String>, asid: impl Into<String>) -> Self {
        let asid = asid.into();
        let computer = crate::config::normalize_active_computer(&computer.into());
        Self {
            content: TileContent::Session(asid.clone()),
            asid: Some(asid),
            computer: Some(computer),
            ..Self::default()
        }
    }

    pub fn terminal() -> Self {
        Self {
            content: TileContent::Terminal,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    #[allow(dead_code)]
    pub fn is_session(&self) -> bool {
        self.content.is_session()
    }

    pub fn is_terminal(&self) -> bool {
        self.content.is_terminal()
    }

    pub fn set_session(&mut self, asid: impl Into<String>) {
        let asid = asid.into();
        if self.asid.as_deref() != Some(asid.as_str()) {
            self.computer = None;
        }
        self.asid = Some(asid.clone());
        self.term_tab = None;
        self.content = TileContent::Session(asid);
    }

    pub fn set_session_on(&mut self, computer: impl Into<String>, asid: impl Into<String>) {
        let asid = asid.into();
        let computer = crate::config::normalize_active_computer(&computer.into());
        self.computer = Some(computer);
        self.asid = Some(asid.clone());
        self.term_tab = None;
        self.content = TileContent::Session(asid);
    }

    pub fn set_terminal(&mut self) {
        self.asid = None;
        self.computer = None;
        self.content = TileContent::Terminal;
    }

    pub fn set_terminal_tab(&mut self, tab: usize) {
        self.asid = None;
        self.computer = None;
        self.term_tab = Some(tab);
        self.content = TileContent::Terminal;
    }

    pub fn to_persist_key(&self, default_computer: &str) -> Option<String> {
        match &self.content {
            TileContent::Session(id) => match self.computer.as_deref() {
                Some(comp) if !comp.is_empty() && comp != default_computer => {
                    Some(format!("session@{comp}:{id}"))
                }
                _ => Some(id.clone()),
            },
            other => other.to_persist_key(),
        }
    }
}

fn parse_persisted_session_key(key: &str) -> Option<(Option<&str>, &str)> {
    if key == "terminal" || key.starts_with("diff:") || key.starts_with("custom:") {
        return None;
    }
    if let Some(rest) = key.strip_prefix("session@") {
        if let Some((comp, asid)) = rest.split_once(':') {
            return Some((Some(comp), asid));
        }
    }
    if let Some(asid) = key.strip_prefix("session:") {
        return Some((None, asid));
    }
    Some((None, key))
}

/// How many sessions/windows may be open side by side.
pub const MAX_TILES: usize = 8;

static INITIAL_CONFIG: OnceLock<DesktopConfig> = OnceLock::new();
static INITIAL_CONFIG_META: OnceLock<(PathBuf, Option<String>)> = OnceLock::new();

/// Hand the loaded config to the UI before the window opens.
pub fn seed_config(config: DesktopConfig) {
    keymap::sync_active_keymap(&config.keymap);
    let _ = INITIAL_CONFIG.set(config);
}

/// Hand the user config path and any startup JSONC parse error to the UI.
pub fn seed_config_status(path: PathBuf, broken: Option<String>) {
    let _ = INITIAL_CONFIG_META.set((path, broken));
}

/// Cached per-computer workspace state so switching machines is instant.
#[derive(Default)]
pub struct ComputerData {
    session_dock_selection: Option<(String, bool)>,
    focused_slot: Option<SessionSlot>,
    start_draft: Option<TextEdit>,
    start_folder: Option<(TextEdit, bool)>,
    form_inputs: HashMap<String, TextEdit>,
    pub session_open_errors: HashMap<String, String>,
    pub pending_receipts: Vec<Update>,
    pub pending_submit: Option<(u64, Slot)>,
    /// Submitted draft text and dropped skill args for non-echoed submits (`/` & `$`),
    /// so we only clear matching drafts and toast `"Skill started"` after acceptance.
    pub pending_submit_detail: Option<(u64, String, Option<String>)>,
    pub pending_start: Option<(String, u64)>,
    pub echoes: HashMap<String, Vec<echo::Echo>>,
    pub tile_tree: Option<crate::config::TileNode>,
    pub sessions: Vec<AgentSessionInfo>,
    pub directories: HashMap<String, DirInfo>,
    pub known_projects: HashMap<String, Vec<AgentProject>>,
    pub agent_projects: HashMap<String, Vec<AgentProject>>,
    pub agents: Vec<AgentDiscoveryInfo>,
    pub selected: Option<String>,
    pub timelines: HashMap<String, timeline::SessionTimeline>,
    pub tasks: Vec<TaskRow>,
    pub staged: Vec<StagedFile>,
    pub branches: HashMap<String, BranchInfo>,
    pub tiles: Vec<Tile>,
    pub focus: usize,
    pub mode: Mode,
}

/// In-session timeline search state (Ctrl+F).
#[derive(Clone, Debug, Default)]
pub struct TimelineSearch {
    pub active: bool,
    pub query: TextEdit,
    pub matches: Vec<String>,
    pub active_index: usize,
}

/// Main-thread UI state owned by Rune.
/// Unsent composer draft text, pills, staged attachments, and local image
/// previews stashed while browsing Up/Down prompt history.
#[derive(Clone)]
pub struct PromptDraftStash {
    pub draft: TextEdit,
    pub staged: Vec<StagedFile>,
    pub previews: Vec<(u64, PathBuf)>,
}

pub struct UiState {
    pub session_open_errors: HashMap<String, String>,
    computer_generations: HashMap<String, u64>,
    pub commands: CommandSender,
    /// A mirror of the owner's config: what the pages show, kept in step with
    /// every [`ConfigEdit`] sent to the core.
    pub cfg: DesktopConfig,
    /// Path to `<config_dir>/config.json`.
    pub user_config_path: PathBuf,
    /// Syntax/read error when `<config_dir>/config.json` failed to parse.
    pub user_config_broken: Option<String>,
    pub dark: bool,
    pub system_dark: std::cell::Cell<Option<bool>>,
    pub omarchy_dark: std::cell::Cell<Option<bool>>,
    pub system_reduced_motion: std::cell::Cell<bool>,
    pub mode: Mode,
    pub settings_tab: SettingsTab,
    pub sidebar: PaneState,
    pub right: PaneState,
    pub right_open: bool,
    /// The right drawer, rather than a session tile, owns pane shortcuts.
    pub dock_focused: bool,
    /// Target session binding for the Git and Activity panels (follow focus or pinned).
    pub panel_target: PanelTarget,
    /// Normalized pointer position `[-1.0..=1.0, -1.0..=1.0]` over Home for 2.5D depth parallax.
    pub home_pointer: [f32; 2],
    /// The open dropdown or row menu.
    pub menu: Option<OpenMenu>,

    pub sessions: Vec<AgentSessionInfo>,
    pub directories: HashMap<String, DirInfo>,
    pub known_projects: HashMap<String, Vec<AgentProject>>,
    /// The start page's project choices, per agent.
    pub agent_projects: HashMap<String, Vec<AgentProject>>,
    pub agents: Vec<AgentDiscoveryInfo>,

    pub selected: Option<String>,
    /// Timelines on screen, by asid: the focused session's and every tile's
    /// (`timeline::SessionTimeline`; drawn by `timeline::session_view`).
    pub timelines: HashMap<String, timeline::SessionTimeline>,
    /// Full-size image above its originating session or plugin.
    pub zoom: Option<Box<viewer::Viewer>>,
    /// A subagent's session shown read-only over its parent.
    pub detail: Option<timeline::DetailSheet>,
    /// The timeline row open in the right-hand detail pane (`parts::pane`).
    pub inspect: Option<Inspect>,
    /// The detail pane's width.
    pub inspect_pane: PaneState,
    /// How wide the right-hand panes may be in this window (`panes.rs`).
    pub fits: panes::Fits,
    /// A timeline row's context menu, where it was asked for.
    pub row_menu: Option<RowMenu>,
    /// The session whose context sheet is open (`timeline::context_meter`).
    pub context_open: Option<String>,
    /// Sessions currently executing a context compaction.
    pub compacting_sessions: HashSet<String>,
    /// Account rate windows by agent, once asked for (`None`: it has none).
    pub account_limits: HashMap<String, Option<serde_json::Value>>,
    /// Agents whose account limits are currently being fetched/refreshed.
    pub account_limits_loading: HashSet<String>,
    pub agent_details: std::collections::HashSet<String>,
    pub status: String,
    pub hub_label: String,
    pub error: Option<UiError>,
    pub error_at: Option<std::time::Instant>,

    pub draft: TextEdit,
    pub start_draft: TextEdit,
    pub start_agent: String,
    pub start_agent_explicit: bool,
    pub start_cwd: TextEdit,
    start_cwd_explicit: bool,
    pub start_worktree: bool,
    /// The start page's model and mode picks; `None` leaves the agent's own.
    pub start_model: Option<ModelRef>,
    pub start_model_explicit: bool,
    pub start_mode: Option<String>,
    pub start_catalog: Option<Arc<CatalogView>>,
    start_catalog_request: u64,
    start_catalog_failed: bool,
    pub completions: Vec<DirectoryEntry>,
    pub staged: Vec<StagedFile>,
    pub start_staged: Vec<StagedFile>,
    pub queue: Vec<InboxItem>,
    pub file_hits: Vec<FileHit>,
    /// Monotonic counter for `@` file searches; stale async results are dropped.
    pub file_search_generation: u64,
    pub catalog: Option<Arc<CatalogView>>,
    catalog_request: u64,
    pub branches: HashMap<String, BranchInfo>,
    /// Computers `@` may name.
    pub peers: Vec<PeerMention>,
    /// Cached display name of this physical machine (from local gateway's
    /// `"self"` peer entry), preserved when connected to a remote computer so
    /// switching to `mini` never renames "This computer" to `mini`.
    pub local_computer_name: Option<String>,
    /// Per-computer cached state for instant switching between workspaces.
    pub computer_data: HashMap<String, ComputerData>,
    /// Remembered owning computer per `asid` across fleet & tile opens.
    pub session_computers: HashMap<String, String>,
    /// Esc dismissed a composer popup at this query start; forgotten when the
    /// trigger leaves the draft (App `dismissedAt`).
    pub popup_dismissed_at: Option<usize>,
    /// The composer popup's keyboard row: (query start, term, row).
    pub popup_active: Option<(usize, String, usize)>,
    /// Active tab inside the `@` mention popup.
    pub mention_tab: composer::MentionTab,
    /// Dedicated search input and page for the `@` popup's Sessions tab.
    pub mention_session_search: TextEdit,
    pub mention_session_page: usize,
    /// Dedicated search input and page for the `@` popup's Files tab.
    pub mention_file_search: TextEdit,
    pub mention_file_page: usize,
    /// File paths inserted as `@` mentions (App `fileTokens`), for highlight /
    /// atomic delete of typed paths still standing in the draft.
    pub mention_file_tokens: Vec<String>,
    /// Whether a file drag from the OS is hovering over an attachment drop zone.
    pub drop_hover: bool,
    /// Previous draft text + caret, for App-style atomic mention backspace.
    pub draft_snap: String,
    pub draft_snap_caret: usize,
    pub auto_approve: HashMap<String, bool>,
    pub next_token: u64,
    pub deferred_attachments: HashMap<(String, Option<String>), Vec<StagedFile>>,
    pub pending_file_targets: HashMap<u64, (String, Option<String>)>,
    pub pending_image_uploads: std::collections::HashSet<u64>,
    /// Immediate local preview paths for in-flight image attachments keyed by `draft_token`.
    pub pending_image_previews: HashMap<u64, PathBuf>,
    /// Submit requested while an attachment upload was still finishing
    /// (`(slot, computer, session_asid, queue)`), flushed on stage completion.
    pub pending_staged_send: Option<(Slot, String, Option<String>, bool)>,
    pub pending_submit: Option<(u64, Slot)>,
    /// Submitted draft text and dropped skill args for non-echoed submits (`/` & `$`),
    /// so we only clear matching drafts and toast `"Skill started"` after acceptance.
    pub pending_submit_detail: Option<(u64, String, Option<String>)>,
    /// Prompts shown before the gateway's row for them arrives, by session
    /// (`ui/echo.rs`).
    pub echoes: HashMap<String, Vec<echo::Echo>>,
    /// Bumped when an echo comes, changes or goes (the timeline's version).
    pub echo_rev: u64,
    /// Echoed submits the gateway has not answered yet (their echo may
    /// already be gone, its row arrived first).
    pub echo_tokens: HashSet<u64>,
    /// Sessions a Shepherd start was adopted into whose timeline is being
    /// read, and how far that read got: rows that streamed in newer than it
    /// survive it (`on_snapshot_on`).
    pub adoption_reads: HashMap<String, AdoptionRead>,
    /// Staged `(computer, asid) -> ModelRef` overrides awaiting Gateway
    /// confirmation, so background metadata/runtime updates do not snap the
    /// composer pill back to the previous model while a switch is in flight.
    pub staged_session_models: HashMap<(String, String), ModelRef>,
    /// Model switches deferred because a legacy Gateway refused switching on a
    /// busy ACP turn; automatically re-dispatched as soon as the turn finishes.
    pub deferred_model_switches: HashMap<(String, String), ModelRef>,
    /// Optimistically deleted `(computer, asid)` entries held for a short grace
    /// window so in-flight list polls do not flash a deleted row back into the
    /// sidebar before `hub.delete` finishes; cleared on error so failed deletes
    /// recover on refresh.
    pub pending_deletes: HashMap<(String, String), std::time::Instant>,

    pub diff_stat: DiffStat,
    pub diff: Option<DiffState>,
    pub show_diff: bool,
    pub diff_active_file: usize,
    pub revert_staged: bool,
    pub git_branch_query: TextEdit,

    pub tasks: Vec<TaskRow>,
    pub task_cwd: Option<String>,
    pub task_goal: TextEdit,
    pub descendants: Vec<AgentSessionInfo>,
    /// Per-root-session descendants cache so each split tile renders its own Session Tree.
    pub descendants_by_root: HashMap<String, Vec<AgentSessionInfo>>,
    pub saved_permissions: Vec<SavedPermission>,
    pub shells: Vec<ShellRow>,
    pub worktrees: Vec<WorktreeRow>,
    /// Per-session Developer Git Workbench state, keyed by `asid`.
    pub git_panels: HashMap<String, git_panel::GitPanelState>,
    /// Repository PR index keyed by `(repo_key, head_branch)` so every session
    /// row and composer on a PR branch resolves its `#PRID` badge immediately.
    pub repo_prs: HashMap<(String, String), crate::hub::GitPrRow>,
    /// First-class Activity (Queue + Tree + capability-gated extras) panel state.
    pub activity_panel: activity_panel::ActivityPanelState,
    /// Guards against stale in-flight `Update::Shells` after switching sessions/computers.
    inspector_shells_expect: bool,
    /// Guards against stale in-flight `Update::Worktrees` after switching sessions/computers.
    inspector_worktrees_expect: bool,

    pub search: TextEdit,
    pub sidebar_all_sessions: bool,
    pub sidebar_opened: HashMap<String, u64>,
    pub sidebar_expanded_groups: HashSet<String>,
    pub sidebar_collapsed_groups: HashSet<String>,
    pub pairing_target: Option<String>,
    pub pairing_attempt: u64,
    pub pairing_offer: Option<crate::platform::pairing::PairingOffer>,
    pub pairing_code_input: TextEdit,
    pub pairing_token_input: TextEdit,
    pub pairing_url_input: TextEdit,
    pub pairing_manual_token_mode: bool,
    pub pairing_busy: bool,
    pub pairing_error: Option<String>,
    /// The sidebar's "In messages" hits (`ui/search.rs`).
    pub content: search::ContentSearch,
    /// A hit being opened: its row is revealed once its session is loaded.
    pub jump: Option<search::PendingJump>,
    /// Why the link to the gateway is down, while it is.
    pub hub_down: Option<String>,
    /// The Desktop's own connection to each computer of the fleet.
    pub computer_links: HashMap<String, crate::model::fleet_attention::LinkState>,
    /// When gaining window focus last asked the core to check the connection.
    connection_checked_at: Option<std::time::Instant>,
    /// Inline rename of a session row (its asid and computer) and the text being typed.
    pub rename_asid: Option<String>,
    pub rename_computer: Option<String>,
    pub rename_edit: TextEdit,
    /// Inline rename of a project row (its id) and the text being typed.
    pub rename_project: Option<String>,
    pub project_edit: TextEdit,
    pub open_projects: HashMap<String, bool>,
    /// When this window first saw each working session working (`ui/running.rs`).
    pub busy_since: HashMap<String, u64>,
    /// The start card's folder picker filter (`ui/home.rs`).
    pub folder_query: TextEdit,
    pub model_query: TextEdit,
    pub model_picker: model_picker::PickerState,
    pub full_projects: HashSet<String>,

    /// Pending prompts per session, from snapshots and events.
    pub waiting_perms: HashMap<String, Vec<PermissionRequest>>,
    pub waiting_forms: HashMap<String, Vec<FormRequest>>,
    /// The Inbox page's selection and when each prompt first arrived.
    pub inbox_view: inbox::InboxView,
    pub fleet_pending: HashMap<String, Vec<crate::model::fleet_attention::Pending>>,
    /// The Tasks page's selection, filters and task histories.
    pub tasks_view: tasks::TasksView,
    pub orchestration: orchestration::View,
    /// Form answers, by `form id / field key`.
    pub form_inputs: HashMap<String, TextEdit>,

    pub agent_inputs: HashMap<String, TextEdit>,
    pub agent_errors: HashMap<String, String>,
    pub mcp_hub: settings::mcp_hub::McpHubState,
    /// Settings → Agents: the connected gateway's agent settings.
    pub agent_settings: settings::agents::AgentSettingsView,
    /// Settings → Agents: the connected gateway's agent configuration.
    pub agent_config: settings::agent_config::AgentConfigView,
    pub cwd_input: TextEdit,
    /// Themes: the library, the gallery, running installs, the link field.
    pub theme_library: Arc<Vec<ThemeEntry>>,
    pub theme_gallery: Arc<GalleryView>,
    /// Gallery card pictures keyed by theme id (`ThemeUpdate::Preview`).
    pub theme_previews: HashMap<String, PathBuf>,
    pub theme_jobs: HashMap<String, Job>,
    pub theme_url: TextEdit,
    pub plugin_source: TextEdit,
    pub plugin_query: TextEdit,
    pub plugin_category: Option<crate::plugin::PluginCategory>,
    pub plugin_fields: HashMap<(String, String), HashMap<(String, String), TextEdit>>,
    pub diagnostic_filter: settings::DiagnosticFilter,
    pub computer_unpair: settings::computers::Unpair,
    pub(crate) managed_remote_computer: Option<String>,
    pub(crate) remote_computers: HashMap<String, settings::remote_computer::RemoteComputerState>,
    forgotten_computers: HashSet<String>,
    pub local_revoke: settings::revoke_device::State,
    pub(crate) local_invite: Option<settings::local_devices::InvitePanel>,
    pub(crate) local_gateway: settings::local_gateway::LocalGatewayPanel,
    pub(crate) terminal_access: settings::terminal_access::TerminalAccessPanel,
    pub gateway_setup: Option<crate::platform::gateway_bootstrap::Status>,
    desktop_update_panel: bool,
    restart_checkpoint_pending: bool,
    restart_on_frame: bool,
    pub desktop_update: crate::platform::update::Status,
    pub gateway_update: crate::platform::update::GatewayStatus,
    pub local_pairings: crate::platform::paired_devices::List,
    pub(crate) plugin_packages: package_activity::PackageActivity,
    /// Settings → Themes: the search over both grids.
    pub theme_query: TextEdit,
    pub theme_tab: settings::ThemeTab,
    pub gallery_limit: usize,
    pub toasts: Vec<ToastItem>,
    toast_seq: u64,
    /// Theme / cover decode cache (wakes the app when an image is ready).
    pub images: Option<ImageCache>,
    /// Launch / theme-switch splash while the core warms up.
    pub splash: Option<splash::Splash>,
    /// Previous session id before last switch (for Ctrl+Tab switching).
    pub last_selected: Option<String>,
    /// Legacy global prompt history list (kept for config migration/compatibility).
    pub prompt_history: Vec<String>,
    /// Per-session prompt history entries (text + attached images/files), keyed by `asid` or `"__start__"`.
    pub session_prompt_history:
        std::collections::BTreeMap<String, Vec<crate::config::PromptHistoryEntry>>,
    /// Per-session Up/Down history recall cursor.
    pub prompt_history_cursors: HashMap<String, usize>,
    /// Per-session stashed unsent draft (text, pills, staged attachments, and local previews) while browsing history.
    pub prompt_history_stashes: HashMap<String, PromptDraftStash>,
    /// Whether the composer prompt history picker popup is open.
    pub composer_history_open: bool,
    pub composer_queue_expanded: bool,
    pub composer_queue_page: Option<String>,
    /// Timeline in-session search state (Ctrl+F in session mode).
    pub timeline_search: TimelineSearch,
    /// First agents discovery finished (empty list still counts).
    pub agents_seen: bool,
    /// Whether the interactive welcome & quick-start guide was opened on demand.
    pub welcome_open: bool,
    /// Active step inside the 3-step welcome & quick-start wizard.
    pub welcome_step: welcome::WelcomeStep,
    /// What the desktop keeps on disk (Settings → Storage), once scanned.
    pub storage: Option<crate::model::storage::StorageReport>,
    pub gateway_storage: std::collections::BTreeMap<
        String,
        Result<Option<muqun_gateway::platform::storage_usage::StorageReport>, String>,
    >,
    /// The terminal panel on the right (`ui/terminal_panel.rs`).
    pub term: terminal_panel::TermPanel,
    /// What the status icon last showed (`ui/tray.rs`).
    tray_shown: Option<tray::TrayShown>,
    /// The command palette (`ui/palette.rs`), when open.
    pub palette: Option<palette::Palette>,
    /// Filter query and keyboard cursor inside an empty split pane's session picker.
    pub tile_pick_query: TextEdit,
    pub tile_pick_selected: usize,
    /// The keyboard shortcuts sheet (`ui/shortcuts.rs`), when open.
    pub keys_sheet: Option<shortcuts::Sheet>,
    /// Global leader key timestamp when armed (`Which-Key` mode).
    pub leader_armed: Option<std::time::Instant>,
    /// Active 2nd-level semantic sub-group in `Which-Key` mode (`+session`, `+window`, etc.).
    pub leader_group: Option<keymap::LeaderGroup>,
    /// Most recently focused `(computer, asid)` agent session, and the session
    /// to return focus to when a popped floating Git / `lazygit` window closes.
    pub last_session_focus: Option<(String, String)>,
    pub git_return_session: Option<(String, String)>,
    pub git_lazygit_unavailable_on: Option<String>,
    /// Active shortcut recording target in `Settings → Shortcuts`.
    pub recording_key: Option<keymap::RecordingTarget>,
    /// Sink for any overlay `TextInput` during its exit transition after close.
    pub closed_edit: TextEdit,
    /// Dictation in progress (`ui/voice.rs`).
    pub voice: Option<voice::Dictation>,
    /// Settings → Voice's fields.
    pub voice_form: voice::VoiceForm,
    /// The file viewer overlay ([`UiState::open_file`]).
    pub viewer: Option<viewer::Viewer>,
    /// A file reference being looked for on the linked computers
    /// (`ui/file_lookup.rs`), and the last lookup's number.
    pub file_lookup: Option<file_lookup::FileLookup>,
    pub file_lookup_attempts: u64,
    /// Pictures from other computers the timeline shows, by what was asked
    /// (`ui/file_lookup.rs`); asked for while a row is built.
    pub pictures:
        std::cell::RefCell<HashMap<crate::model::media::PictureKey, crate::model::media::Picture>>,
    /// Per session, the pictures fetched for it without the owner asking and
    /// their bytes; and which session each such fetch counts against.
    pub picture_budget: std::cell::RefCell<HashMap<String, (u32, u64)>>,
    pub picture_owner: std::cell::RefCell<HashMap<crate::model::media::PictureKey, String>>,
    /// Sessions open side by side (empty when one session fills the pane).
    pub tiles: Vec<Tile>,
    /// The tile the keyboard and the composer belong to.
    pub focus: usize,
    /// How the tiles sit (`dwindle.rs`); [`UiState::tile_layout`] reads it.
    pub tile_tree: crate::config::TileNode,
    /// Temporarily maximized tile index (Omarchy `Super+Alt+F`).
    pub zoomed_tile: Option<usize>,
    /// Active drag-and-drop state when reordering or re-splitting tiles by their header.
    pub tile_card_drag: Option<tiles::TileCardDrag>,
    /// An empty tile waiting for the next opened session.
    pub pending_tile: Option<usize>,
    /// Pending optimistic session being created from home composer: (placeholder_asid, token).
    pub pending_start: Option<(String, u64)>,
    /// The split's size on screen, for splitting and the gaps' drags.
    pub tile_grid: [f32; 2],
    /// Active tile split gap path being dragged.
    pub tile_drag: Option<Vec<bool>>,
    /// Active drag of a plugin tab out of the right Dock toward the tile grid.
    pub dock_plugin_drag: Option<tiles::DockPluginDrag>,
    /// The saved split was put back once sessions were listed.
    tiles_restored: bool,
    /// Registered desktop plugins.
    pub plugins: crate::plugin::PluginRegistry,
    /// Active plugin opened in the full-screen Page slot (`PluginSlot::Page`).
    pub active_plugin_page: Option<String>,
    pub plugin_page_origin: Option<crate::plugin::PluginSlot>,
    moving_plugin_view: Option<(String, String)>,
    /// Active plugin opened in the right-hand Drawer slot (`PluginSlot::Drawer`).
    pub active_plugin_drawer: Option<String>,
    /// Active plugin opened in the centered Modal slot (`PluginSlot::Modal`).
    pub active_plugin_modal: Option<String>,
    pub(crate) dock_tabs: Vec<String>,
    hidden_dock_tab: Option<String>,
    draft_sync: session_drafts::DraftSync,
    pub(crate) browser: crate::plugin::browser::Browser,
    /// Interactive text buffer for the Quick Notes (`"quicknotes"`) scratchpad plugin.
    pub quick_notes_edit: TextEdit,
    /// Persistent or active notes per quick notes tile.
    pub quick_notes: HashMap<String, String>,
    /// Probed status of the plugin runtime (`bun`) for System & Diagnostics.
    pub runtime_statuses: Vec<muqun_gateway::platform::runtimes::RuntimeStatus>,
    /// Runtimes currently being installed or updated in the background.
    pub runtime_installing: HashSet<muqun_gateway::platform::runtimes::RuntimeKind>,
    /// Inline plugin/diagram code-fence blocks toggled to raw source view (`"<plugin>:<block_key>"`).
    pub fence_source_open: HashSet<String>,
    /// Canonical SHA-256 digest of the last `config.json` applied by a `"config.sync"` plugin
    /// (suppresses re-emitting `onConfigChanged` echo loops for that write).
    pub last_plugin_synced_digest: Option<String>,
    mcp_capabilities_boot_synced: bool,
    /// Agents whose session list has arrived (split restore waits for them).
    listed_agents: HashSet<String>,
}

impl UiState {
    pub fn new(commands: CommandSender) -> Self {
        let cfg = INITIAL_CONFIG.get().cloned().unwrap_or_default();
        let (user_config_path, user_config_broken) =
            INITIAL_CONFIG_META.get().cloned().unwrap_or_else(|| {
                let default_path = crate::platform::directories()
                    .map(|(dir, _)| dir.join(crate::config::CONFIG_FILE))
                    .unwrap_or_else(|_| PathBuf::from(crate::config::CONFIG_FILE));
                (default_path, None)
            });
        let dark = !matches!(cfg.appearance.scheme, Scheme::Light);
        let mut draft = TextEdit::new("").rich();
        draft.focused = true;
        let start_draft = TextEdit::new(
            cfg.general
                .drafts
                .get(crate::config::START_DRAFT)
                .cloned()
                .unwrap_or_default(),
        )
        .rich();
        let cwd_input = TextEdit::new(
            cfg.general
                .default_cwd
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        let start_agent = cfg.general.last_agent.clone().unwrap_or_default();
        let prompt_history = cfg.ui.prompt_history.clone();
        let session_prompt_history = cfg.ui.session_prompt_history.clone();
        let start_cwd_text = if !matches!(cfg.current_computer.as_str(), "" | "self" | "local") {
            "~".to_owned()
        } else if !start_agent.is_empty() {
            cfg.general.initial_cwd(&start_agent).display().to_string()
        } else {
            String::new()
        };
        let mut s = Self {
            commands,
            session_open_errors: HashMap::new(),
            computer_generations: HashMap::new(),
            dark,
            system_dark: Default::default(),
            omarchy_dark: Default::default(),
            system_reduced_motion: Default::default(),
            mode: Mode::Home,
            settings_tab: SettingsTab::Agents,
            sidebar: PaneState::new(260.0)
                .range(180.0, 420.0)
                .with_width(cfg.ui.sidebar()),
            right: PaneState::new(320.0)
                .range(240.0, panes::UNBOUNDED)
                .with_width(cfg.ui.right()),
            right_open: false,
            dock_focused: false,
            panel_target: PanelTarget::FollowFocused,
            home_pointer: [0.0, 0.0],
            menu: None,
            sessions: Vec::new(),
            directories: HashMap::new(),
            known_projects: HashMap::new(),
            agent_projects: HashMap::new(),
            agents: Vec::new(),
            selected: None,
            timelines: HashMap::new(),
            zoom: None,
            detail: None,
            inspect: None,
            inspect_pane: PaneState::new(440.0).range(320.0, panes::UNBOUNDED),
            fits: panes::Fits::default(),
            row_menu: None,
            context_open: None,
            compacting_sessions: HashSet::new(),
            account_limits: HashMap::new(),
            account_limits_loading: HashSet::new(),
            agent_details: std::collections::HashSet::new(),
            status: "Starting…".into(),
            hub_label: String::new(),
            error: None,
            error_at: None,
            draft,
            start_draft,
            start_agent,
            start_agent_explicit: false,
            start_cwd: TextEdit::new(start_cwd_text),
            start_cwd_explicit: false,
            start_worktree: false,
            start_model: None,
            start_model_explicit: false,
            start_mode: None,
            start_catalog: None,
            start_catalog_request: 0,
            start_catalog_failed: false,
            completions: Vec::new(),
            staged: Vec::new(),
            start_staged: Vec::new(),
            queue: Vec::new(),
            file_hits: Vec::new(),
            file_search_generation: 0,
            catalog: None,
            catalog_request: 0,
            branches: HashMap::new(),
            peers: Vec::new(),
            local_computer_name: None,
            computer_data: HashMap::new(),
            session_computers: HashMap::new(),
            popup_dismissed_at: None,
            popup_active: None,
            mention_tab: composer::MentionTab::default(),
            mention_session_search: TextEdit::new(""),
            mention_session_page: 0,
            mention_file_search: TextEdit::new(""),
            mention_file_page: 0,
            mention_file_tokens: Vec::new(),
            drop_hover: false,
            draft_snap: String::new(),
            draft_snap_caret: 0,
            auto_approve: HashMap::new(),
            next_token: 1,
            deferred_attachments: Default::default(),
            pending_file_targets: Default::default(),
            pending_image_uploads: Default::default(),
            pending_image_previews: HashMap::new(),
            pending_staged_send: None,
            pending_submit: None,
            pending_submit_detail: None,
            echoes: HashMap::new(),
            echo_rev: 0,
            echo_tokens: HashSet::new(),
            adoption_reads: HashMap::new(),
            staged_session_models: HashMap::new(),
            deferred_model_switches: HashMap::new(),
            pending_deletes: HashMap::new(),
            diff_stat: DiffStat::default(),
            diff: None,
            show_diff: false,
            diff_active_file: 0,
            revert_staged: false,
            git_branch_query: TextEdit::new(""),
            tasks: Vec::new(),
            task_cwd: None,
            task_goal: TextEdit::new(""),
            descendants: Vec::new(),
            descendants_by_root: HashMap::new(),
            saved_permissions: Vec::new(),
            shells: Vec::new(),
            worktrees: Vec::new(),
            git_panels: HashMap::new(),
            repo_prs: HashMap::new(),
            activity_panel: activity_panel::ActivityPanelState::default(),
            inspector_shells_expect: true,
            inspector_worktrees_expect: true,
            search: TextEdit::new(""),
            sidebar_all_sessions: cfg.ui.sidebar_all_sessions,
            sidebar_opened: HashMap::new(),
            sidebar_expanded_groups: HashSet::new(),
            sidebar_collapsed_groups: HashSet::new(),
            pairing_target: None,
            pairing_attempt: 0,
            pairing_offer: None,
            pairing_code_input: TextEdit::new(""),
            pairing_token_input: TextEdit::new(""),
            pairing_url_input: TextEdit::new(""),
            pairing_manual_token_mode: false,
            pairing_busy: false,
            pairing_error: None,
            content: Default::default(),
            jump: None,
            hub_down: None,
            computer_links: HashMap::new(),
            connection_checked_at: None,
            rename_asid: None,
            rename_computer: None,
            rename_edit: TextEdit::new(""),
            rename_project: None,
            project_edit: TextEdit::new(""),
            open_projects: HashMap::new(),
            busy_since: HashMap::new(),
            folder_query: TextEdit::new(""),
            model_query: TextEdit::new(""),
            model_picker: Default::default(),
            full_projects: HashSet::new(),
            waiting_perms: HashMap::new(),
            waiting_forms: HashMap::new(),
            inbox_view: Default::default(),
            fleet_pending: HashMap::new(),
            tasks_view: Default::default(),
            orchestration: Default::default(),
            form_inputs: HashMap::new(),
            agent_inputs: HashMap::new(),
            agent_errors: HashMap::new(),
            mcp_hub: Default::default(),
            agent_settings: Default::default(),
            agent_config: Default::default(),
            cwd_input,
            theme_library: Arc::new(Vec::new()),
            theme_gallery: Arc::new(GalleryView::default()),
            theme_previews: HashMap::new(),
            theme_jobs: HashMap::new(),
            theme_url: TextEdit::new(""),
            plugin_source: TextEdit::new(""),
            plugin_query: TextEdit::new(""),
            plugin_category: None,
            plugin_fields: HashMap::new(),
            diagnostic_filter: Default::default(),
            local_invite: None,
            local_gateway: Default::default(),
            terminal_access: Default::default(),
            gateway_setup: gateway_setup::required(crate::platform::gateway_bootstrap::status()),
            desktop_update_panel: false,
            restart_checkpoint_pending: false,
            restart_on_frame: false,
            desktop_update: Default::default(),
            gateway_update: Default::default(),
            local_pairings: Default::default(),
            local_revoke: Default::default(),
            computer_unpair: Default::default(),
            managed_remote_computer: None,
            remote_computers: HashMap::new(),
            forgotten_computers: HashSet::new(),
            plugin_packages: Default::default(),
            theme_query: TextEdit::new(""),
            theme_tab: settings::ThemeTab::Installed,
            gallery_limit: GALLERY_PAGE,
            toasts: Vec::new(),
            toast_seq: 0,
            images: None,
            splash: None,
            last_selected: None,
            prompt_history,
            session_prompt_history,
            prompt_history_cursors: HashMap::new(),
            prompt_history_stashes: HashMap::new(),
            composer_history_open: false,
            composer_queue_expanded: false,
            composer_queue_page: None,
            timeline_search: TimelineSearch::default(),
            agents_seen: false,
            welcome_open: false,
            welcome_step: welcome::WelcomeStep::Agents,
            storage: None,
            gateway_storage: Default::default(),
            viewer: None,
            file_lookup: None,
            file_lookup_attempts: 0,
            pictures: Default::default(),
            picture_budget: Default::default(),
            picture_owner: Default::default(),
            voice: None,
            palette: None,
            tile_pick_query: TextEdit::new(""),
            tile_pick_selected: 0,
            keys_sheet: None,
            leader_armed: None,
            leader_group: None,
            last_session_focus: None,
            git_return_session: None,
            git_lazygit_unavailable_on: None,
            recording_key: None,
            closed_edit: TextEdit::new(""),
            tray_shown: None,
            voice_form: voice::VoiceForm::new(&cfg.voice),
            term: terminal_panel::TermPanel::new(cfg.ui.terminal()),
            tiles: Vec::new(),
            focus: 0,
            tile_tree: crate::config::TileNode::Leaf(0),
            zoomed_tile: None,
            tile_card_drag: None,
            pending_tile: None,
            pending_start: None,
            tile_grid: [0.0; 2],
            tile_drag: None,
            dock_plugin_drag: None,
            listed_agents: HashSet::new(),
            tiles_restored: false,
            plugins: crate::plugin::PluginRegistry::default_registry(),
            active_plugin_page: None,
            plugin_page_origin: None,
            moving_plugin_view: None,
            active_plugin_drawer: None,
            active_plugin_modal: None,
            dock_tabs: Vec::new(),
            hidden_dock_tab: None,
            draft_sync: session_drafts::DraftSync::default(),
            browser: Default::default(),
            quick_notes_edit: TextEdit::new(""),
            quick_notes: HashMap::new(),
            runtime_statuses: Vec::new(),
            runtime_installing: HashSet::new(),
            fence_source_open: HashSet::new(),
            last_plugin_synced_digest: None,
            mcp_capabilities_boot_synced: false,
            user_config_path,
            user_config_broken,
            cfg,
        };
        keymap::sync_active_keymap(&s.cfg.keymap);
        if let Some(err) = s.user_config_broken.clone() {
            let title = copy::tr(s.cfg.general.language, "Invalid config.json");
            s.notify(ToastLevel::Error, title, Some(err));
        }
        s.arm_splash(splash::SplashKind::Boot);
        s.check_voice_key();
        s
    }

    /// Cover the shell with the launch stage; boot also kicks background loads.
    pub fn arm_splash(&mut self, kind: splash::SplashKind) {
        if kind == splash::SplashKind::Boot {
            self.kick_boot_preload();
        }
        if self.cfg.appearance.reduced_motion || self.cfg.appearance.reduced_transparency {
            self.splash = None;
            return;
        }
        self.splash = Some(splash::Splash::start(kind));
    }

    /// Agents, themes, and tasks load while the splash is up.
    fn kick_boot_preload(&mut self) {
        self.send(Command::Refresh);
        self.send(Command::ThemeRefresh);
        self.send(Command::RefreshTasks);
        self.send(Command::ProbeRuntimes);
    }

    /// Install the image cache once the window can wake it.
    pub fn install_images(&mut self, waker: rune::Waker) {
        self.term.waker = Some(waker.clone());
        let cache = ImageCache::new(waker);
        let scheme = self.scheme();
        // Start decoding what the first frames draw, keeping handles warm in
        // `art::image` so the splash and workspace share the exact decoded texture.
        for art in [
            crate::theme::apply::launch(scheme),
            crate::theme::apply::backdrop(scheme, true),
            crate::theme::apply::backdrop(scheme, false),
            crate::theme::apply::home_artwork(scheme),
            crate::theme::apply::composer_decoration(scheme),
        ]
        .into_iter()
        .flatten()
        {
            let _ = art::image(&cache, &art.bytes);
        }
        self.images = Some(cache);
    }

    /// Keep the window waking while the splash is animating.
    /// Every frame Rune asks: the splash and a recording's waveform animate.
    pub fn poll_frame(&mut self, t: f64, tx: &mut Tx) -> bool {
        if std::mem::take(&mut self.restart_on_frame) {
            tx.quit();
            return true;
        }
        if !self.mcp_capabilities_boot_synced {
            self.mcp_capabilities_boot_synced = true;
            crate::plugin::mcp_capability::schedule_reconcile(
                &self.plugins,
                &self.cfg.plugins_disabled,
            );
        }
        let mut plugins = false;
        for plugin in self.plugins.all() {
            plugins |= plugin.poll(self, tx);
        }
        self.poll_shared_drafts(tx);
        let voice = self.poll_voice();
        let fit = self.fit_panes();
        if LAYOUT_DIRTY.swap(false, Ordering::AcqRel) {
            self.persist_layout();
        }
        let toasts = self.poll_toasts(tx);
        let term = self.poll_terminal(t, tx);
        let search = self.poll_search(tx);
        let echoes = self.poll_echoes(tx);
        let sign_in = settings::mcp_hub::poll_sign_in(self, tx);
        orchestration::poll_unanswered(self, tx);
        self.poll_local_invite(tx)
            | self.poll_splash(t, tx)
            | voice
            | fit
            | toasts
            | term
            | search
            | echoes
            | sign_in
            | plugins
    }

    pub fn poll_splash(&mut self, t: f64, _: &mut Tx) -> bool {
        let Some(splash) = self.splash.as_mut() else {
            return false;
        };
        let hub_ready = !self.hub_label.is_empty();
        if !splash.tick(t, self.agents_seen, hub_ready) {
            self.splash = None;
            return true;
        }
        true
    }

    // ---- helpers the pages share -------------------------------------------------

    pub fn send(&self, command: Command) {
        commands::send(&self.commands, command);
    }

    /// The window gained focus: have the core check the shown computer's
    /// connection and re-read what is on screen, at most once per
    /// [`CONNECTION_CHECK_EVERY`].
    pub fn check_connection_on_focus(&mut self) {
        let now = std::time::Instant::now();
        if self
            .connection_checked_at
            .is_some_and(|at| now.duration_since(at) < CONNECTION_CHECK_EVERY)
        {
            return;
        }
        self.connection_checked_at = Some(now);
        self.send(Command::CheckConnection);
    }

    /// Fold a config edit into the mirror and tell the core.
    pub fn edit(&mut self, edit: ConfigEdit) {
        self.cfg.apply(edit.clone());
        if let ConfigEdit::PluginEnabled { plugin, .. } = &edit {
            let enabled = crate::plugin::is_enabled(plugin, &self.cfg.plugins_disabled);
            if let Some(instance) = self.plugins.get(plugin) {
                instance.enabled_changed(enabled);
            }
            if !enabled {
                self.palette = None;
                self.menu = None;
                self.close_plugin_windows(plugin);
            }
            crate::plugin::mcp_capability::schedule_reconcile(
                &self.plugins,
                &self.cfg.plugins_disabled,
            );
        }
        keymap::sync_active_keymap(&self.cfg.keymap);
        if matches!(edit, ConfigEdit::FlatToolCalls(_)) {
            self.sync_tool_grouping();
        }
        self.sync_tray();
        self.send(Command::Edit(edit));
    }

    /// Every open timeline follows the "Group tool calls" setting.
    fn sync_tool_grouping(&mut self) {
        let flat = self.cfg.general.flat_tool_calls;
        let mut to_load: Vec<(String, String)> = Vec::new();
        for (asid, tl) in &mut self.timelines {
            tl.set_flat(flat);
            if flat {
                let gids: Vec<String> = tl
                    .items
                    .iter()
                    .filter_map(|i| match &i.part {
                        muqun_gateway::agents::AgentPart::ToolGroup(g)
                            if g.single_item.is_none() =>
                        {
                            Some(g.group_id.clone())
                        }
                        _ => None,
                    })
                    .filter(|gid| tl.needs_group_load(gid))
                    .collect();
                for gid in gids {
                    to_load.push((asid.clone(), gid));
                }
            }
        }
        for (asid, gid) in to_load {
            self.request_group_items(&asid, &gid);
        }
    }

    /// Open `<config_dir>/config.json` in the system editor/handler.
    pub fn open_user_config(&mut self) {
        self.send(Command::OpenUserConfig);
    }

    /// Manually reload `<config_dir>/config.json` from disk.
    pub fn reload_user_config(&mut self) {
        self.send(Command::ReloadUserConfig);
    }

    fn receive_user_config_reload(
        &mut self,
        user_cfg: Option<crate::config::UserConfigFile>,
        broken: Option<String>,
        recovered: bool,
        toast_error: Option<String>,
        manual: bool,
    ) {
        self.user_config_broken = broken;
        if let Some(user_cfg) = user_cfg {
            let old_theme = self.cfg.appearance.theme_id.clone();
            let old_scheme = self.cfg.appearance.scheme;
            let old_cwd = self.cfg.general.default_cwd.clone();
            let old_editor = self.cfg.general.editor_command.clone();
            let old_voice = self.cfg.voice.clone();
            let old_disabled = self.cfg.plugins_disabled.clone();

            self.cfg.apply_user_config(user_cfg);
            self.dark = self.effective_dark();
            keymap::sync_active_keymap(&self.cfg.keymap);
            self.sync_tool_grouping();

            if old_cwd != self.cfg.general.default_cwd && !self.cwd_input.focused {
                self.cwd_input = TextEdit::new(
                    self.cfg
                        .general
                        .default_cwd
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                );
            }
            if old_editor != self.cfg.general.editor_command {
                self.agent_inputs
                    .retain(|key, ed| key != "editor" || ed.focused);
            }
            self.agent_inputs.retain(|_, ed| ed.focused);
            self.agent_errors.clear();
            if old_voice != self.cfg.voice {
                let key_saved = self.voice_form.key_saved;
                self.voice_form = voice::VoiceForm::new(&self.cfg.voice);
                self.voice_form.key_saved = key_saved;
            }
            if old_disabled != self.cfg.plugins_disabled {
                for plugin in self.plugins.all() {
                    let id = plugin.id().to_owned();
                    let was = crate::plugin::is_enabled(&id, &old_disabled);
                    let now = crate::plugin::is_enabled(&id, &self.cfg.plugins_disabled);
                    if was != now {
                        plugin.enabled_changed(now);
                        if !now {
                            self.palette = None;
                            self.menu = None;
                            self.close_plugin_windows(&id);
                        }
                    }
                }
                crate::plugin::mcp_capability::schedule_reconcile(
                    &self.plugins,
                    &self.cfg.plugins_disabled,
                );
            }
            let new_theme = self.cfg.appearance.theme_id.clone();
            if old_theme != new_theme || old_scheme != self.cfg.appearance.scheme {
                self.send(Command::ThemeApply(new_theme, self.cfg.appearance.scheme));
            }
        }

        let lang = self.cfg.general.language;
        if let Some(err) = toast_error {
            self.notify(
                ToastLevel::Error,
                copy::tr(lang, "Invalid config.json"),
                Some(err),
            );
        } else if recovered {
            self.notify(
                ToastLevel::Success,
                copy::tr(lang, "Configuration reloaded"),
                Some(copy::tr(lang, "config.json syntax is valid again.")),
            );
        } else if manual {
            self.notify(
                ToastLevel::Success,
                copy::tr(lang, "Configuration reloaded"),
                None,
            );
        } else if self.user_config_broken.is_none() {
            self.toast(copy::tr(lang, "Configuration reloaded"), None);
        }
    }

    /// Whether the global Leader key (`Which-Key` mode) is currently armed.
    /// Stays open until Esc, a completed chord, or a Leader double-tap — no auto-timeout.
    pub fn is_leader_armed(&self) -> bool {
        self.leader_armed.is_some()
    }

    /// Arm the global Leader key (`Which-Key` mode).
    pub fn arm_leader(&mut self, _tx: &mut Tx) {
        let now = std::time::Instant::now();
        self.leader_armed = Some(now);
        self.leader_group = None;
        self.term.prefix_armed = Some(now);
    }

    /// Enter a 2nd-level semantic sub-group in `Which-Key` mode.
    pub fn arm_leader_group(&mut self, group: keymap::LeaderGroup, _tx: &mut Tx) {
        let now = std::time::Instant::now();
        self.leader_armed = Some(now);
        self.leader_group = Some(group);
        self.term.prefix_armed = Some(now);
    }

    /// Disarm the global Leader key (`Which-Key` mode).
    pub fn disarm_leader(&mut self) {
        self.leader_armed = None;
        self.leader_group = None;
        self.term.prefix_armed = None;
    }

    /// Whether a terminal pane or tile currently holds keyboard focus.
    pub fn is_terminal_focused(&self) -> bool {
        if self.in_split() {
            self.tiles.get(self.focus).is_some_and(|t| t.is_terminal()) && self.term.sink.focused
        } else {
            self.term.open && self.term.sink.focused
        }
    }

    pub fn session_by_id(&self, asid: &str) -> Option<&AgentSessionInfo> {
        if self.selected.as_deref() == Some(asid) {
            if let Some(comp) = self
                .tiles
                .get(self.focus)
                .filter(|t| t.asid.as_deref() == Some(asid))
                .and_then(|t| t.computer.as_deref())
            {
                if let Some(info) = self.session_on_computer(comp, asid) {
                    return Some(info);
                }
            }
        }
        if let Some(comp) = self
            .tiles
            .iter()
            .find(|t| t.asid.as_deref() == Some(asid))
            .and_then(|t| t.computer.as_deref())
        {
            if let Some(info) = self.session_on_computer(comp, asid) {
                return Some(info);
            }
        }
        if let Some(info) = self.sessions.iter().find(|s| s.asid.0 == asid) {
            return Some(info);
        }
        if let Some(comp) = self.session_computers.get(asid) {
            if let Some(info) = self.session_on_computer(comp, asid) {
                return Some(info);
            }
        }
        for (cid, data) in &self.computer_data {
            if cid == "all" || self.forgotten_computers.contains(cid) {
                continue;
            }
            if let Some(info) = data.sessions.iter().find(|s| s.asid.0 == asid) {
                return Some(info);
            }
        }
        None
    }

    pub fn session_mut_by_id(&mut self, asid: &str) -> Option<&mut AgentSessionInfo> {
        let target: Option<(Option<String>, usize)> = (|| {
            if let Some(comp) = self.computer_of_session(asid) {
                if comp == self.current_computer() {
                    if let Some(pos) = self.sessions.iter().position(|s| s.asid.0 == asid) {
                        return Some((None, pos));
                    }
                } else if let Some(data) = self.computer_data.get(&comp) {
                    if let Some(pos) = data.sessions.iter().position(|s| s.asid.0 == asid) {
                        return Some((Some(comp), pos));
                    }
                }
            }
            if let Some(pos) = self.sessions.iter().position(|s| s.asid.0 == asid) {
                return Some((None, pos));
            }
            for (cid, data) in &self.computer_data {
                if cid == "all" || self.forgotten_computers.contains(cid) {
                    continue;
                }
                if let Some(pos) = data.sessions.iter().position(|s| s.asid.0 == asid) {
                    return Some((Some(cid.clone()), pos));
                }
            }
            None
        })();
        match target {
            Some((None, pos)) => self.sessions.get_mut(pos),
            Some((Some(comp), pos)) => self
                .computer_data
                .get_mut(&comp)
                .and_then(|d| d.sessions.get_mut(pos)),
            None => None,
        }
    }

    pub fn agents_for_computer(&self, computer: &str) -> &[AgentDiscoveryInfo] {
        let computer = crate::config::normalize_active_computer(computer);
        if computer == self.current_computer() {
            &self.agents
        } else {
            self.computer_data
                .get(&computer)
                .map(|d| d.agents.as_slice())
                .filter(|a| !a.is_empty())
                .unwrap_or(&self.agents)
        }
    }

    pub fn agents_for_session(&self, asid: &str) -> &[AgentDiscoveryInfo] {
        match self.computer_of_session(asid) {
            Some(comp) => self.agents_for_computer(&comp),
            None => &self.agents,
        }
    }

    /// Whole-session forking does not imply a message cutoff is supported.
    /// Unknown/older discoveries fail closed until an adapter explicitly advertises it.
    pub(super) fn can_fork_from_message(&self, asid: &str) -> bool {
        let Some(session) = self.session_by_id(asid) else {
            return false;
        };
        if session.runtime.as_ref().is_some_and(|runtime| {
            runtime.interaction != muqun_gateway::agents::RuntimeInteraction::Native
        }) {
            return false;
        }
        self.agents_for_session(asid)
            .iter()
            .find(|agent| agent.id == session.agent_id)
            .is_some_and(|agent| {
                ["sessionFork", "sessionForkFromMessage"].iter().all(|key| {
                    agent
                        .features
                        .extra
                        .get(*key)
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                })
            })
    }

    /// Moving a session's working directory requires explicit `sessionMove`
    /// advertisement from the owning computer's discovered agent catalog.
    pub(super) fn can_move_session(&self, computer: &str, asid: &str) -> bool {
        let Some(session) = self
            .session_on_computer(computer, asid)
            .or_else(|| self.session_by_id(asid))
        else {
            return false;
        };
        if session.runtime.as_ref().is_some_and(|runtime| {
            runtime.interaction != muqun_gateway::agents::RuntimeInteraction::Native
        }) {
            return false;
        }
        self.agents_for_computer(computer)
            .iter()
            .find(|agent| agent.id == session.agent_id || agent.kind == session.agent_id)
            .is_some_and(|agent| {
                agent
                    .features
                    .extra
                    .get("sessionMove")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
            })
    }

    pub fn current(&self) -> Option<&AgentSessionInfo> {
        self.selected.as_deref().and_then(|a| self.session_by_id(a))
    }

    pub fn busy(&self) -> bool {
        self.current().is_some_and(|s| {
            matches!(
                s.status,
                AgentSessionStatus::Busy | AgentSessionStatus::Retry
            )
        })
    }

    pub fn agent_name(&self, id: &str) -> String {
        if let Some(found) = self.agents.iter().find(|a| a.id == id || a.kind == id) {
            if !found.name.is_empty() {
                return found.name.clone();
            }
        }
        for data in self.computer_data.values() {
            if let Some(found) = data.agents.iter().find(|a| a.id == id || a.kind == id) {
                if !found.name.is_empty() {
                    return found.name.clone();
                }
            }
        }
        agents::name(id, &self.agents)
    }

    pub fn current_computer(&self) -> &str {
        match self.cfg.current_computer.as_str() {
            "" | "self" | "all" => "local",
            other => other,
        }
    }

    pub fn sidebar_computer(&self) -> &str {
        match self.cfg.sidebar_computer.as_str() {
            "" | "self" => "local",
            other => other,
        }
    }

    /// Concise display name for a computer (prefers the local machine's actual
    /// hostname from local peer discovery over the generic "This computer" label).
    pub fn computer_short_name(&self, id: &str) -> String {
        if matches!(id, "" | "local" | "self") {
            if let Some(name) = self
                .local_computer_name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
            {
                return name.to_string();
            }
            if !Self::is_remote_computer_id(self.current_computer()) {
                if let Some(local_peer) = self
                    .peers
                    .iter()
                    .find(|p| matches!(p.server_id.as_str(), "self" | "local"))
                    .filter(|p| !p.name.trim().is_empty())
                {
                    return local_peer.name.clone();
                }
            }
            if let Some(host) = local_host_name() {
                return host;
            }
        }
        self.computer_name(id)
    }

    /// Look up session metadata on a specific computer (active hub or cached peer).
    pub fn session_on_computer(&self, computer: &str, asid: &str) -> Option<&AgentSessionInfo> {
        let computer = if matches!(computer, "" | "self") {
            "local"
        } else {
            computer
        };
        if computer == self.current_computer() {
            self.sessions.iter().find(|s| s.asid.0 == asid)
        } else {
            self.computer_data
                .get(computer)
                .and_then(|data| data.sessions.iter().find(|s| s.asid.0 == asid))
        }
    }

    /// Sessions visible in the sidebar for the currently selected `sidebar_computer()` scope.
    pub fn sidebar_sessions(&self) -> Vec<(String, &AgentSessionInfo)> {
        // What runs say, read once (one pass over the runs), then a lookup
        // per session.
        let runs = session_lineage::RunLineage::new(&self.orchestration.runs).internal;
        let hidden = |computer: &str, info: &AgentSessionInfo| {
            self.is_subagent_session_on(computer, info) || runs.contains(info.asid.0.as_str())
        };
        let scope = self.sidebar_computer();
        let curr = self.current_computer();
        let mut out = Vec::new();
        if scope == "all" {
            for info in &self.sessions {
                if !hidden(curr, info) {
                    out.push((curr.to_string(), info));
                }
            }
            for (cid, data) in &self.computer_data {
                if cid == curr || cid == "all" || self.forgotten_computers.contains(cid) {
                    continue;
                }
                for info in &data.sessions {
                    if !hidden(cid, info) {
                        out.push((cid.clone(), info));
                    }
                }
            }
        } else if scope == curr {
            for info in &self.sessions {
                if !hidden(curr, info) {
                    out.push((curr.to_string(), info));
                }
            }
        } else if let Some(data) = self.computer_data.get(scope) {
            if !self.forgotten_computers.contains(scope) {
                for info in &data.sessions {
                    if !hidden(scope, info) {
                        out.push((scope.to_string(), info));
                    }
                }
            }
        }
        out
    }

    /// Activity state for a session on `computer` (supports non-active peers in sidebar).
    pub fn activity_on(&self, computer: &str, info: &AgentSessionInfo) -> Activity {
        let computer = crate::config::normalize_active_computer(computer);
        if (computer == self.current_computer()
            || self.session_open_on_computer(&computer, &info.asid.0))
            && self.session_waiting(&info.asid.0)
        {
            return Activity::NeedsYou;
        }
        if computer == self.current_computer() {
            return self.activity(info);
        }
        if self
            .fleet_pending
            .get(&computer)
            .is_some_and(|items| items.iter().any(|p| p.asid == info.asid.0))
        {
            return Activity::NeedsYou;
        }
        match info.status {
            AgentSessionStatus::Busy | AgentSessionStatus::Retry => Activity::Working,
            AgentSessionStatus::Failed => Activity::Failed,
            AgentSessionStatus::Idle
            | AgentSessionStatus::Interrupted
            | AgentSessionStatus::Unknown => Activity::Idle,
        }
    }

    pub fn can_connect_new_local_gateway(&self) -> bool {
        self.current_computer() == "local"
            && self.selected.is_none()
            && self.tiles.is_empty()
            && self.busy_since.is_empty()
            && self.pending_submit.is_none()
            && self.pending_start.is_none()
            && self.start_draft.text.trim().is_empty()
            && !self.term.open
            && !self.cfg.general.gateway_local_only
    }

    pub fn computer_name(&self, id: &str) -> String {
        let language = self.cfg.general.language;
        if id == "all" {
            copy::tr(language, "All computers")
        } else if id == "local" || id == "self" {
            copy::tr(language, "This computer")
        } else if let Some(peer) = self
            .peers
            .iter()
            .find(|p| p.server_id == id || p.name == id)
        {
            peer.name.clone()
        } else if let Some(p) = self.cfg.computers.get(id) {
            if !p.name.is_empty() {
                p.name.clone()
            } else {
                id.to_string()
            }
        } else {
            id.to_string()
        }
    }

    #[allow(dead_code)]
    pub fn computer_color(&self, id: &str) -> rune::Color {
        let dark = self.effective_dark();
        if let Some(accent) = self.cfg.accent_for(id) {
            crate::theme::agents::computer_color(accent, dark)
        } else {
            crate::theme::agents::computer_color(id, dark)
        }
    }

    pub fn all_computers(&self) -> Vec<crate::hub::PeerMention> {
        let mut list = self.peers.clone();
        let curr = self.current_computer();
        let local_label = self.computer_short_name("local");
        if let Some(local_entry) = list
            .iter_mut()
            .find(|p| matches!(p.server_id.as_str(), "self" | "local"))
        {
            local_entry.name = local_label;
        } else {
            list.insert(
                0,
                crate::hub::PeerMention {
                    server_id: "local".into(),
                    name: local_label,
                    reachable: true,
                    revoked: false,
                    current: curr == "local" || curr == "self",
                    url: None,
                    machine_id: None,
                },
            );
        }
        for (id, profile) in &self.cfg.computers {
            if profile.url.is_none() && profile.token.is_none() {
                continue;
            }
            if !list.iter().any(|p| &p.server_id == id) {
                list.push(crate::hub::PeerMention {
                    server_id: id.clone(),
                    name: if profile.name.is_empty() {
                        id.clone()
                    } else {
                        profile.name.clone()
                    },
                    reachable: true,
                    revoked: false,
                    current: curr == id,
                    url: profile.url.clone(),
                    machine_id: Some(id.clone()),
                });
            }
        }
        let is_curr_local = matches!(curr, "local" | "self");
        for p in &mut list {
            let is_local = matches!(p.server_id.as_str(), "local" | "self");
            p.current = if is_local {
                is_curr_local
            } else {
                curr == p.server_id
            };
        }
        list
    }

    pub fn is_computer_paired(&self, computer_id: &str) -> bool {
        if computer_id == "local" || computer_id == "self" || computer_id == "all" {
            return true;
        }
        self.cfg
            .computers
            .get(computer_id)
            .and_then(|p| p.token.as_ref())
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false)
    }

    pub(crate) fn computer_needs_pairing(&self, computer_id: &str) -> bool {
        if matches!(computer_id, "" | "local" | "self" | "all") {
            return false;
        }
        if self.is_computer_paired(computer_id) {
            return false;
        }
        self.peer_by_id(computer_id).is_some() || self.cfg.computers.contains_key(computer_id)
    }

    pub fn peer_by_id(&self, computer_id: &str) -> Option<&PeerMention> {
        self.peers
            .iter()
            .find(|p| p.server_id == computer_id || p.name == computer_id)
    }

    pub fn peer_url(&self, computer_id: &str) -> Option<String> {
        let profile = self.cfg.computers.get(computer_id);
        if let Some(saved) = profile
            .filter(|p| p.token.is_some())
            .and_then(|p| p.url.clone())
        {
            return Some(saved);
        }
        self.peer_by_id(computer_id)
            .and_then(|p| p.url.clone())
            .or_else(|| profile.and_then(|p| p.url.clone()))
    }

    pub fn resolve_computer_id(&self, name_or_id: &str) -> Option<String> {
        let trimmed = name_or_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        if matches!(trimmed, "local" | "self") {
            return Some("local".to_string());
        }
        if self.cfg.computers.contains_key(trimmed) {
            return Some(trimmed.to_string());
        }
        if let Some(peer) = self
            .peers
            .iter()
            .find(|p| p.server_id == trimmed || p.name == trimmed)
        {
            return Some(crate::config::normalize_active_computer(&peer.server_id));
        }
        for (id, profile) in &self.cfg.computers {
            if profile.name == trimmed {
                return Some(id.clone());
            }
        }
        None
    }

    pub fn tile_computer(&self, i: usize) -> String {
        self.tiles
            .get(i)
            .and_then(|t| {
                t.computer.clone().or_else(|| {
                    t.asid.as_deref().and_then(|asid| {
                        let curr = self.current_computer();
                        if curr != "all" && self.sessions.iter().any(|s| s.asid.0 == asid) {
                            return Some(curr.to_string());
                        }
                        for (cid, cdata) in &self.computer_data {
                            if cid != "all" && cdata.sessions.iter().any(|s| s.asid.0 == asid) {
                                return Some(cid.clone());
                            }
                        }
                        self.session_computers.get(asid).cloned()
                    })
                })
            })
            .unwrap_or_else(|| self.current_computer().to_string())
    }

    pub fn tile_of_on(&self, computer: &str, asid: &str) -> Option<usize> {
        let computer = crate::config::normalize_active_computer(computer);
        self.tiles
            .iter()
            .enumerate()
            .position(|(i, t)| t.asid.as_deref() == Some(asid) && self.tile_computer(i) == computer)
    }

    pub fn has_cross_computer_tiles(&self) -> bool {
        let curr = self.current_computer();
        let mut seen: Option<String> = None;
        for (i, t) in self.tiles.iter().enumerate() {
            if t.asid.is_none() {
                continue;
            }
            let comp = self.tile_computer(i);
            if comp != curr {
                return true;
            }
            if let Some(ref prev) = seen {
                if prev != &comp {
                    return true;
                }
            } else {
                seen = Some(comp);
            }
        }
        false
    }

    pub fn has_any_open_session_on(&self, computer: &str) -> bool {
        let computer = crate::config::normalize_active_computer(computer);
        if !self.in_split() {
            return self.selected.is_some() && self.active_session_computer() == computer;
        }
        self.tiles
            .iter()
            .enumerate()
            .any(|(i, t)| t.asid.is_some() && self.tile_computer(i) == computer)
    }

    pub fn session_open_on_computer(&self, computer: &str, asid: &str) -> bool {
        let computer = crate::config::normalize_active_computer(computer);
        if self.tile_of_on(&computer, asid).is_some() {
            return true;
        }
        if !self.in_split()
            && self.selected.as_deref() == Some(asid)
            && self.active_session_computer() == computer
        {
            return true;
        }
        self.detail_asids().iter().any(|d| d == asid)
            && self.computer_of_session(asid).as_deref() == Some(computer.as_str())
    }

    fn has_open_session_on_other_computer(&self, asid: &str, computer: &str) -> bool {
        let computer = crate::config::normalize_active_computer(computer);
        if self.in_split() {
            return self.tiles.iter().enumerate().any(|(i, t)| {
                t.asid.as_deref() == Some(asid) && self.tile_computer(i) != computer
            });
        }
        self.selected.as_deref() == Some(asid) && self.active_session_computer() != computer
    }

    pub(crate) fn sync_session_computer(&self, computer: &str, asid: &str) {
        let computer = crate::config::normalize_active_computer(computer);
        if !asid.starts_with("new-") && computer != self.current_computer() {
            self.send(Command::BindSessionComputer {
                computer,
                asid: AgentSessionId(asid.to_owned()),
            });
        }
    }

    pub(crate) fn flush_deferred_model_switch(
        &mut self,
        computer: &str,
        asid: &str,
        status: AgentSessionStatus,
    ) {
        if matches!(status, AgentSessionStatus::Busy | AgentSessionStatus::Retry) {
            return;
        }
        let key = (computer.to_owned(), asid.to_owned());
        let Some(model) = self.deferred_model_switches.remove(&key) else {
            return;
        };
        self.staged_session_models.insert(key, model.clone());
        self.sync_session_computer(computer, asid);
        self.send(Command::Compose(
            crate::model::compose::ComposeCommand::SwitchModel {
                asid: AgentSessionId(asid.to_owned()),
                model,
            },
        ));
    }

    pub(crate) fn send_open_tile(&self, computer: Option<&str>, asid: &str) {
        if asid.starts_with("new-") {
            return;
        }
        if let Some(comp) = computer {
            self.sync_session_computer(comp, asid);
        }
        self.send(Command::OpenTile(AgentSessionId(asid.to_owned())));
    }

    pub fn computer_of_session(&self, asid: &str) -> Option<String> {
        if self.selected.as_deref() == Some(asid) {
            if let Some(comp) = self
                .tiles
                .get(self.focus)
                .filter(|t| t.asid.as_deref() == Some(asid))
                .and_then(|t| t.computer.as_ref())
            {
                return Some(comp.clone());
            }
        }
        if let Some(comp) = self
            .tiles
            .iter()
            .find(|t| t.asid.as_deref() == Some(asid))
            .and_then(|t| t.computer.as_ref())
        {
            return Some(comp.clone());
        }
        let curr = self.current_computer();
        if curr != "all" && self.sessions.iter().any(|s| s.asid.0 == asid) {
            return Some(curr.to_string());
        }
        for (cid, cdata) in &self.computer_data {
            if cid == "all" {
                continue;
            }
            if cdata.sessions.iter().any(|s| s.asid.0 == asid) {
                return Some(cid.clone());
            }
        }
        if let Some(comp) = self.session_computers.get(asid) {
            return Some(comp.clone());
        }
        if self.sessions.iter().any(|s| s.asid.0 == asid) {
            return Some("local".to_string());
        }
        None
    }

    /// The computer that owns the active session (or the currently selected computer).
    pub fn active_session_computer(&self) -> String {
        if let Some(tile) = self.tiles.get(self.focus) {
            if tile.asid.as_deref() == self.selected.as_deref() && self.selected.is_some() {
                if let Some(ref comp) = tile.computer {
                    return comp.clone();
                }
            }
        }
        if let Some(asid) = self.selected.as_deref() {
            if let Some(comp) = self.computer_of_session(asid) {
                return comp;
            }
        }
        self.current_computer().to_string()
    }

    /// Whether `computer_id` names a paired remote computer rather than this machine.
    pub fn is_remote_computer_id(computer_id: &str) -> bool {
        !matches!(computer_id, "" | "local" | "self" | "all")
    }

    /// Whether the active session (or currently selected computer) runs on a remote computer.
    pub fn is_remote_session(&self) -> bool {
        Self::is_remote_computer_id(&self.active_session_computer())
    }

    /// Build a [`crate::hub::LocalGateway`] credential for a saved remote computer.
    pub fn remote_gateway_for(&self, computer_id: &str) -> Option<crate::hub::LocalGateway> {
        if !Self::is_remote_computer_id(computer_id) {
            return None;
        }
        let profile = self.cfg.computers.get(computer_id)?;
        let token = profile
            .token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())?;
        let url = self
            .peer_url(computer_id)
            .map(|u| u.trim().to_owned())
            .filter(|u| !u.is_empty())?;
        Some(crate::hub::LocalGateway {
            url,
            token: token.to_owned(),
            device_id: profile.device_id.clone(),
            transport_key: profile.transport_key.clone(),
        })
    }

    pub fn retry_open_session(&mut self, asid: &str) {
        let computer = self
            .computer_of_session(asid)
            .unwrap_or_else(|| self.current_computer().to_string());
        if !self.in_split() && computer != self.current_computer() {
            self.switch_computer(computer.clone());
        }
        self.session_open_errors.remove(asid);
        self.sync_session_computer(&computer, asid);
        if self.in_split() && self.selected.as_deref() != Some(asid) {
            self.send(Command::OpenTile(AgentSessionId(asid.to_owned())));
        } else {
            self.send(Command::OpenSession(AgentSessionId(asid.to_owned())));
        }
    }

    pub fn open_manual_pairing(&mut self) {
        self.open_pairing(String::new());
        self.pairing_url_input.focused = true;
        self.pairing_code_input.focused = false;
    }

    fn begin_pairing(&mut self, address: &str) -> Option<(u64, String)> {
        if self.pairing_busy {
            return None;
        }
        match crate::platform::pairing::gateway_url(address) {
            Ok(url) => {
                self.pairing_attempt = self.pairing_attempt.wrapping_add(1);
                self.pairing_busy = true;
                self.pairing_error = None;
                Some((self.pairing_attempt, url))
            }
            Err(e) => {
                self.pairing_error = Some(e.to_string());
                None
            }
        }
    }

    pub fn open_pairing(&mut self, target_id: String) {
        let default_url = self.peer_url(&target_id).unwrap_or_default();
        let url_empty = default_url.trim().is_empty();
        self.pairing_target = Some(target_id);
        self.pairing_offer = None;
        self.pairing_busy = false;
        self.pairing_error = None;
        self.pairing_manual_token_mode = false;
        self.pairing_code_input.clear();
        self.pairing_code_input.focused = false;
        self.pairing_token_input.clear();
        self.pairing_token_input.focused = false;
        self.pairing_url_input = TextEdit::new(default_url);
        self.pairing_url_input.focused = url_empty;
    }

    pub fn close_pairing(&mut self) {
        self.pairing_target = None;
        self.pairing_offer = None;
        self.pairing_busy = false;
        self.pairing_error = None;
        self.pairing_manual_token_mode = false;
        self.pairing_code_input.clear();
        self.pairing_code_input.focused = false;
        self.pairing_token_input.clear();
        self.pairing_token_input.focused = false;
        self.pairing_url_input.focused = false;
    }

    fn start_default_directory(&self, agent: &str) -> PathBuf {
        if self.current_computer() == "local" {
            self.cfg.general.initial_cwd(agent)
        } else {
            PathBuf::from("~")
        }
    }

    pub fn set_sidebar_computer(&mut self, id: String) {
        let id = crate::config::normalize_sidebar_computer(&id);
        if id != "all" && !self.is_computer_paired(&id) {
            self.open_pairing(id);
            return;
        }
        self.cfg.sidebar_computer = id.clone();
        self.edit(ConfigEdit::SidebarComputer(id.clone()));
        if id == "all" {
            self.send(Command::RefreshFleetSessions(None));
        } else if self.mode == Mode::Home && self.current_computer() != id {
            self.select_home_computer(id);
        } else if self.current_computer() != id {
            self.send(Command::RefreshFleetSessions(Some(id)));
        }
    }

    /// Switch the target computer used on Home (new session) without jumping
    /// away from Home or altering the sidebar computer scope.
    pub fn select_home_computer(&mut self, id: String) {
        let id = crate::config::normalize_active_computer(&id);
        if !self.is_computer_paired(&id) {
            self.open_pairing(id);
            return;
        }
        if self.current_computer() != id {
            self.switch_computer(id);
        }
        self.mode = Mode::Home;
        self.pending_tile = None;
    }

    /// Triggered by the sidebar `+` button: opens Home targeting the sidebar's
    /// filtered computer (if a single paired computer is selected), or keeps
    /// the current active computer when browsing All computers.
    pub fn new_session_from_sidebar(&mut self) {
        let scope = self.sidebar_computer().to_string();
        if scope != "all" && scope != self.current_computer() && self.is_computer_paired(&scope) {
            self.select_home_computer(scope);
        } else {
            self.go(Mode::Home);
        }
    }

    /// Connect to computer `id` from Settings (pairing, "Switch computer") and
    /// make the sidebar's chooser name it too, unless the sidebar shows all
    /// computers. Stays on the current page.
    pub fn connect_computer(&mut self, id: String) {
        self.switch_computer(id);
        let current = crate::config::normalize_sidebar_computer(self.current_computer());
        if self.sidebar_computer() != "all" && self.sidebar_computer() != current {
            self.edit(ConfigEdit::SidebarComputer(current));
        }
    }

    pub fn switch_computer(&mut self, id: String) {
        if id == "all" {
            self.set_sidebar_computer("all".to_string());
            return;
        }
        let id = crate::config::normalize_active_computer(&id);
        let prev = self.current_computer().to_string();
        let shown_changed = prev != id;
        let stay_in_settings = self.mode == Mode::Settings;
        let mut pending_receipts = Vec::new();
        let mut restored_dock_selection = None;
        if prev != id {
            // A read still on its way from the computer left is not applied.
            self.adoption_reads.clear();
            // Reachability belongs to the computer left; the one shown next
            // reports its own (its link and its first reads).
            if self.error.as_ref().is_some_and(|e| e.unreachable) {
                self.error = None;
            }
            self.hub_down = None;
            self.waiting_perms.clear();
            self.waiting_forms.clear();
            self.clear_composer_popup_state();
            self.reset_panel_session_state(true);
            self.persist_draft(Slot::Session);
            let slot = self.take_slot();
            let default_cwd = if id == "local" {
                self.cfg.general.initial_cwd(&self.start_agent)
            } else {
                PathBuf::from("~")
            };
            self.completions.clear();
            self.start_catalog = None;
            self.folder_query = TextEdit::new("");
            let session_dock_selection = self.take_session_dock_selection();
            let data = ComputerData {
                session_dock_selection,
                form_inputs: std::mem::take(&mut self.form_inputs),
                focused_slot: Some(slot),
                start_folder: Some((
                    std::mem::replace(
                        &mut self.start_cwd,
                        TextEdit::new(default_cwd.display().to_string()),
                    ),
                    std::mem::take(&mut self.start_cwd_explicit),
                )),
                start_draft: Some(std::mem::replace(
                    &mut self.start_draft,
                    composer::fresh(""),
                )),
                session_open_errors: std::mem::take(&mut self.session_open_errors),
                pending_receipts: Vec::new(),
                pending_submit: self.pending_submit.take(),
                pending_submit_detail: self.pending_submit_detail.take(),
                pending_start: self.pending_start.take(),
                echoes: std::mem::take(&mut self.echoes),
                tile_tree: Some(self.tile_tree.clone()),
                sessions: std::mem::take(&mut self.sessions),
                directories: std::mem::take(&mut self.directories),
                known_projects: std::mem::take(&mut self.known_projects),
                agent_projects: std::mem::take(&mut self.agent_projects),
                agents: std::mem::take(&mut self.agents),
                selected: self.selected.take(),
                timelines: std::mem::take(&mut self.timelines),
                tasks: std::mem::take(&mut self.tasks),
                staged: std::mem::take(&mut self.start_staged),
                branches: std::mem::take(&mut self.branches),
                tiles: std::mem::take(&mut self.tiles),
                focus: self.focus,
                mode: self.mode,
            };
            if prev != "all" {
                self.computer_data.insert(prev, data);
            }

            if let Some(restored) = self.computer_data.remove(&id) {
                restored_dock_selection = restored.session_dock_selection;
                if let Some((cwd, explicit)) = restored.start_folder {
                    self.start_cwd = cwd;
                    self.start_cwd_explicit = explicit;
                }
                self.form_inputs = restored.form_inputs;
                self.start_draft = restored.start_draft.unwrap_or_else(|| composer::fresh(""));
                self.session_open_errors = restored.session_open_errors;
                self.pending_submit = restored.pending_submit;
                self.pending_submit_detail = restored.pending_submit_detail;
                self.pending_start = restored.pending_start;
                self.echoes = restored.echoes;
                self.tile_tree = restored
                    .tile_tree
                    .unwrap_or(crate::config::TileNode::Leaf(0));
                self.sessions = restored.sessions;
                self.directories = restored.directories;
                self.known_projects = restored.known_projects;
                self.agent_projects = restored.agent_projects;
                self.agents = restored.agents;
                self.selected = restored.selected;
                self.timelines = restored.timelines;
                self.tasks = restored.tasks;
                self.start_staged = restored.staged;
                self.branches = restored.branches;
                self.tiles = if restored.tiles.is_empty() {
                    vec![Tile::default()]
                } else {
                    restored.tiles
                };
                self.focus = restored.focus;
                self.mode = if stay_in_settings {
                    Mode::Settings
                } else {
                    restored.mode
                };
                if let Some(slot) = restored.focused_slot {
                    self.put_slot(slot);
                }
                pending_receipts = restored.pending_receipts;
            } else {
                self.start_staged.clear();
                self.tiles = vec![Tile::default()];
                self.focus = 0;
                self.selected = None;
                self.mode = if stay_in_settings {
                    Mode::Settings
                } else {
                    Mode::Home
                };
            }
        }

        self.cfg.current_computer = id.clone();
        self.restore_session_dock_selection(restored_dock_selection);
        if id != "local" {
            self.start_worktree = false;
        }
        // Receipts can close an optimistic pane or issue follow-up reads.
        // Establish the backend barrier before applying any of them.
        self.send(Command::SwitchComputer(id.clone()));
        self.apply_updates(pending_receipts);
        composer::restore_attachments(self);
        self.edit(ConfigEdit::CurrentComputer(id.clone()));
        self.agent_inputs.clear();
        self.agent_settings = Default::default();
        self.agent_config = Default::default();
        if shown_changed {
            orchestration::on_computer_shown(self);
        }
        self.mcp_hub.reset_for_switch();
        self.gateway_update = crate::platform::update::GatewayStatus::Idle;
        if self.mode == Mode::Settings {
            let tab = self.settings_tab;
            settings::open(self, tab);
        }
        self.agent_errors.clear();
        self.pairing_offer = None;
        self.pairing_busy = false;
        self.pairing_error = None;
        self.pairing_code_input.clear();
        self.pairing_token_input.clear();
        let default_url = self.peer_url(&id).unwrap_or_default();
        self.pairing_url_input = TextEdit::new(default_url);

        for peer in &mut self.peers {
            peer.current = peer.server_id == id || (id == "local" && peer.server_id == "self");
        }

        self.send(Command::Refresh);
        let sessions: Vec<_> = self
            .tiles
            .iter()
            .filter_map(|tile| tile.asid.clone().map(|asid| (tile.computer.clone(), asid)))
            .collect();
        for (comp, asid) in sessions
            .into_iter()
            .filter(|(_, id)| !id.starts_with("new-"))
        {
            self.session_open_errors.remove(&asid);
            self.send_open_tile(comp.as_deref(), &asid);
        }
        if let Some(asid) = self.selected.clone() {
            let active_comp = self.active_session_computer();
            self.sync_session_computer(&active_comp, &asid);
            self.send(Command::FocusSession(AgentSessionId(asid)));
        }
        self.sync_watch();
    }

    pub fn toast(&mut self, title: impl Into<String>, detail: Option<String>) {
        self.notify(ToastLevel::Info, title, detail);
    }

    pub fn toast_error(&mut self, title: impl Into<String>, detail: Option<String>) {
        self.notify(ToastLevel::Error, title, detail);
    }

    pub fn notify(&mut self, level: ToastLevel, title: impl Into<String>, detail: Option<String>) {
        self.add_toast(level, title.into(), detail, None);
    }

    pub fn notify_diagnostic(
        &mut self,
        event: uuid::Uuid,
        level: ToastLevel,
        title: impl Into<String>,
        detail: Option<String>,
    ) {
        self.add_toast(
            level,
            title.into(),
            detail,
            Some(format!("diagnostics:{event}")),
        );
    }

    pub(crate) fn add_toast(
        &mut self,
        level: ToastLevel,
        title: String,
        detail: Option<String>,
        target: Option<String>,
    ) {
        let now = std::time::Instant::now();
        if let Some(existing) = self
            .toasts
            .iter_mut()
            .find(|t| t.target == target && t.title == title && t.detail == detail)
        {
            existing.level = level;
            existing.created_at = now;
            HAS_TOASTS.store(true, Ordering::Release);
            return;
        }
        self.toast_seq += 1;
        self.toasts.push(ToastItem {
            id: self.toast_seq,
            level,
            title,
            detail,
            created_at: now,
            target,
        });
        while self.toasts.len() > MAX_TOASTS {
            self.toasts.remove(0);
        }
        HAS_TOASTS.store(true, Ordering::Release);
    }

    pub fn expire_toasts(&mut self) -> bool {
        let mut changed = false;
        if let Some(ref err) = self.error {
            if !err.unreachable
                && self
                    .error_at
                    .is_some_and(|at| at.elapsed() >= std::time::Duration::from_millis(6000))
            {
                self.error = None;
                self.error_at = None;
                changed = true;
            }
        }
        if !self.toasts.is_empty() {
            let before = self.toasts.len();
            self.toasts.retain(|t| {
                let ttl = if t.level == ToastLevel::Error {
                    5000
                } else {
                    3500
                };
                t.created_at.elapsed() < std::time::Duration::from_millis(ttl)
            });
            if self.toasts.len() != before {
                changed = true;
            }
        }
        let has_expiring_error = self.error.as_ref().is_some_and(|e| !e.unreachable);
        if self.toasts.is_empty() && !has_expiring_error {
            HAS_TOASTS.store(false, Ordering::Release);
        }
        changed
    }

    fn next_toast_wake(&self) -> Option<std::time::Duration> {
        let now = std::time::Instant::now();
        let mut earliest: Option<std::time::Duration> = None;
        let mut consider = |rem: std::time::Duration| {
            earliest = Some(earliest.map_or(rem, |prev| prev.min(rem)));
        };
        if self.error.as_ref().is_some_and(|e| !e.unreachable) {
            if let Some(at) = self.error_at {
                let ttl = std::time::Duration::from_millis(6000);
                consider(ttl.saturating_sub(now.saturating_duration_since(at)));
            }
        }
        for t in &self.toasts {
            let ttl = std::time::Duration::from_millis(if t.level == ToastLevel::Error {
                5000
            } else {
                3500
            });
            consider(ttl.saturating_sub(now.saturating_duration_since(t.created_at)));
        }
        earliest
    }

    pub fn poll_toasts(&mut self, tx: &mut Tx) -> bool {
        if !HAS_TOASTS.load(Ordering::Acquire)
            && self.toasts.is_empty()
            && !self.error.as_ref().is_some_and(|e| !e.unreachable)
        {
            return false;
        }
        let changed = self.expire_toasts();
        if let Some(rem) = self.next_toast_wake() {
            tx.wake_after(rem + std::time::Duration::from_millis(2));
        }
        changed
    }

    /// Clean up an optimistic `new-{token}` session placeholder when creation fails.
    pub fn cleanup_pending_start(&mut self) {
        let Some((pending_asid, _)) = self.pending_start.take() else {
            return;
        };
        self.sessions.retain(|s| s.asid.0 != pending_asid);
        if let Some(mut echoes) = self.echoes.remove(&pending_asid) {
            if self.start_draft.text.trim().is_empty() {
                if let Some(first) = echoes.drain(..).next() {
                    self.start_draft = TextEdit::new(first.text);
                }
            }
        }
        self.timelines.remove(&pending_asid);
        if let Some(i) = self.tile_of(&pending_asid) {
            if self.in_split() {
                self.close_tile(i);
            } else {
                self.tiles[i].asid = None;
                self.tiles[i].content = TileContent::Empty;
            }
        }
        if self.selected.as_deref() == Some(pending_asid.as_str()) {
            self.selected = self
                .last_selected
                .take()
                .filter(|id| self.sessions.iter().any(|s| s.asid.0 == *id));
            if self.selected.is_none() {
                self.mode = Mode::Home;
            }
        }
    }

    pub fn token(&mut self, slot: Slot) -> u64 {
        let token = self.next_token;
        self.next_token += 1;
        self.pending_submit = Some((token, slot));
        token
    }

    pub fn clear_composer_popup_state(&mut self) {
        self.file_hits.clear();
        self.file_search_generation = self.file_search_generation.wrapping_add(1);
        self.popup_dismissed_at = None;
        self.popup_active = None;
        self.mention_file_tokens.clear();
    }

    pub fn is_dark(&self, system: bool) -> bool {
        if self.cfg.appearance.theme_id == crate::theme::omarchy::ID {
            if let Some((id, scheme)) = crate::theme::apply::current_choice() {
                if id == crate::theme::omarchy::ID {
                    return scheme == Scheme::Dark;
                }
            }
        }
        match self.cfg.appearance.scheme {
            Scheme::System => system,
            Scheme::Dark => true,
            Scheme::Light => false,
        }
    }

    pub fn set_scheme(&mut self, scheme: Scheme) {
        self.edit(ConfigEdit::Scheme(scheme));
        self.dark = self.effective_dark();
    }

    /// Waiting prompts across every session: (asid, permission or form count).
    pub fn waiting_count(&self) -> usize {
        let perms: usize = self.waiting_perms.values().map(Vec::len).sum();
        let forms: usize = self.waiting_forms.values().map(Vec::len).sum();
        let tasks = self.tasks.iter().filter(|t| t.state == "waiting").count();
        perms + forms + tasks + self.external_pending().len()
    }

    pub fn external_pending(&self) -> Vec<&crate::model::fleet_attention::Pending> {
        self.fleet_pending
            .values()
            .flatten()
            .filter(|p| {
                let open_here = p.computer == self.current_computer()
                    || self.session_open_on_computer(&p.computer, &p.asid);
                if !open_here {
                    return true;
                }
                if let Some(id) = p.request.strip_prefix("p:") {
                    !self
                        .waiting_perms
                        .get(&p.asid)
                        .is_some_and(|list| list.iter().any(|r| r.id == id))
                } else if let Some(id) = p.request.strip_prefix("f:") {
                    !self
                        .waiting_forms
                        .get(&p.asid)
                        .is_some_and(|list| list.iter().any(|r| r.id == id))
                } else {
                    false
                }
            })
            .collect()
    }

    /// Show session `asid`. In split view it joins as a new pane (or takes
    /// focus where it already is); otherwise it fills the main card.
    pub fn open_session(&mut self, asid: &str) {
        let computer = self
            .computer_of_session(asid)
            .unwrap_or_else(|| self.current_computer().to_string());
        self.open_session_on(&computer, asid);
    }

    pub fn open_session_on(&mut self, computer: &str, asid: &str) {
        let computer = crate::config::normalize_active_computer(computer);
        if self.computer_needs_pairing(&computer) {
            self.open_pairing(computer);
            return;
        }
        self.orchestration.pinned_session = Some(asid.to_string());
        if self.in_split() {
            self.session_open_errors.remove(asid);
            if !self.has_open_session_on_other_computer(asid, &computer) {
                self.session_computers
                    .insert(asid.to_string(), computer.clone());
            }
            self.bump_sidebar_opened(&computer, asid);
            self.release_plugin_page();
            crate::platform::notify::withdraw(&crate::model::fleet_attention::notice_key(
                &computer, asid,
            ));
            if let Some(i) = self.tile_of_on(&computer, asid) {
                self.focus_tile(i);
            } else {
                self.open_in_tile_on(&computer, asid);
            }
            return;
        }
        if self.current_computer() != computer {
            self.switch_computer(computer.clone());
        }
        self.session_computers
            .insert(asid.to_string(), computer.clone());
        self.last_session_focus = Some((computer, asid.to_string()));
        self.open_session_current(asid);
    }

    fn bump_sidebar_opened(&mut self, computer: &str, asid: &str) {
        let computer = crate::config::normalize_active_computer(computer);
        if let Some(root) = self.sidebar_root(asid).map(str::to_owned) {
            let key = format!("{computer}:{root}");
            self.sidebar_opened.insert(key, now_ms());
        }
        if self.sidebar_opened.len() > 256 {
            if let Some(oldest) = self
                .sidebar_opened
                .iter()
                .min_by_key(|(_, time)| *time)
                .map(|(id, _)| id.clone())
            {
                self.sidebar_opened.remove(&oldest);
            }
        }
    }

    pub fn open_notification(&mut self, key: &str) {
        if key == "desktop-update" {
            self.open_settings(SettingsTab::About);
            return;
        }
        if let Some(target) = key.strip_prefix("plugin:") {
            if let Ok((id, action)) = serde_json::from_str::<(String, String)>(target) {
                if let Some(plugin) = self.plugins.get_enabled(&id, &self.cfg.plugins_disabled) {
                    plugin.on_notification_action(self, &action);
                }
            }
            return;
        }
        if let Some(id) = key
            .strip_prefix("diagnostics:")
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
        {
            self.open_settings(SettingsTab::Diagnostics);
            self.diagnostic_filter = Default::default();
            self.diagnostic_filter.selected = Some(id);
            return;
        }
        if let Ok((computer, asid)) = serde_json::from_str::<(String, String)>(key) {
            self.open_session_on(&computer, &asid);
        }
    }

    fn open_session_current(&mut self, asid: &str) {
        let curr = self.current_computer().to_string();
        self.session_open_errors.remove(asid);
        self.bump_sidebar_opened(&curr, asid);
        self.release_plugin_page();
        if self.in_split() && self.tile_of_on(&curr, asid).is_none() {
            crate::platform::notify::withdraw(&crate::model::fleet_attention::notice_key(
                &curr, asid,
            ));
            self.open_in_tile_on(&curr, asid);
            return;
        }
        self.open_here_on(&curr, asid);
    }

    /// Show session `asid` in the focused pane (the main card outside split
    /// view), in place of what it showed.
    fn open_here(&mut self, asid: &str) {
        let comp = self
            .computer_of_session(asid)
            .unwrap_or_else(|| self.current_computer().to_string());
        self.open_here_on(&comp, asid);
    }

    fn open_here_on(&mut self, computer: &str, asid: &str) {
        let computer = crate::config::normalize_active_computer(computer);
        crate::platform::notify::withdraw(&crate::model::fleet_attention::notice_key(
            &computer, asid,
        ));
        if let Some(i) = self.tile_of_on(&computer, asid) {
            if i != self.focus || self.tiles[i].dock_key.is_some() {
                self.focus_tile(i);
                return;
            }
        }
        if !self.has_open_session_on_other_computer(asid, &computer) {
            self.session_computers
                .insert(asid.to_string(), computer.clone());
        }
        let prev = self.selected.clone();
        let changed = self.selected.as_deref() != Some(asid)
            || self
                .tiles
                .get(self.focus)
                .and_then(|t| t.computer.as_deref())
                .is_some_and(|c| c != computer);
        if changed && prev.as_deref() != Some(asid) && prev.is_some() {
            self.last_selected = prev;
        }
        self.selected = Some(asid.to_string());
        self.mode = Mode::Session;
        self.show_diff = false;
        if changed {
            if let Some(tile) = self.tiles.get_mut(self.focus) {
                tile.set_session_on(&computer, asid);
                self.persist_tiles();
                self.sync_watch();
            }
            self.staged.clear();
            self.load_draft_on(&computer, asid);
            self.clear_composer_popup_state();
            self.menu = None;
            self.timelines.remove(asid);
            self.retain_timelines();
            self.queue.clear();
            self.diff_stat = DiffStat::default();
            self.diff = None;
            self.diff_active_file = 0;
            self.show_diff = false;
            self.reset_panel_session_state(false);
        }
        self.status = format!("Opening {asid}");
        let is_optimistic = asid.starts_with("new-")
            || self
                .pending_start
                .as_ref()
                .is_some_and(|(pending, _)| pending == asid);
        if !is_optimistic {
            // Opening a session ends any adoption read still on its way: the
            // projection drops a read for a session no longer open.
            self.adoption_reads.clear();
            self.sync_session_computer(&computer, asid);
            self.send(Command::OpenSession(AgentSessionId(asid.to_string())));
        }
        self.send(Command::Compose(
            crate::model::compose::ComposeCommand::ListPeers,
        ));
        self.sync_tray();
        composer::restore_attachments(self);
    }

    /// Toggle to the most recent previous session (Ctrl+Tab).
    pub fn toggle_recent_session(&mut self) {
        if let Some(last) = self.last_selected.clone() {
            self.open_session(&last);
        }
    }

    /// Active session/start scope key for per-conversation prompt history.
    pub fn prompt_history_scope_for(&self, slot: Slot) -> String {
        match slot {
            Slot::Start => "__start__".to_owned(),
            Slot::Session => self
                .selected
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "__default__".to_owned()),
        }
    }

    pub fn active_prompt_history_scope(&self) -> String {
        let slot = if self.mode == Mode::Session {
            Slot::Session
        } else {
            Slot::Start
        };
        self.prompt_history_scope_for(slot)
    }

    pub fn active_prompt_history_cursor(&self, slot: Slot) -> Option<usize> {
        let scope = self.prompt_history_scope_for(slot);
        self.prompt_history_cursors.get(&scope).copied()
    }

    /// Effective per-session prompt history entries (oldest first): merges any
    /// user messages from that session's loaded timeline (with their images)
    /// ahead of locally recorded composer submissions so existing conversations
    /// immediately recall their own history without cross-session leakage.
    pub fn prompt_history_entries_for(&self, slot: Slot) -> Vec<crate::config::PromptHistoryEntry> {
        use crate::config::{PromptHistoryAttachment, PromptHistoryEntry};
        let scope = self.prompt_history_scope_for(slot);
        let recorded = self
            .session_prompt_history
            .get(&scope)
            .cloned()
            .unwrap_or_default();
        if slot == Slot::Start {
            return recorded;
        }
        let Some(tl) = self.timelines.get(&scope) else {
            return recorded;
        };
        let mut from_timeline: Vec<PromptHistoryEntry> = Vec::new();
        for item in &tl.items {
            if item.role != muqun_gateway::agents::TimelineRole::User {
                continue;
            }
            let muqun_gateway::agents::AgentPart::Text { text: raw } = &item.part else {
                continue;
            };
            if muqun_gateway::agents::ports::agent::task_notice_body(raw).is_some()
                || parts::message::parse_orchestration_notice(raw).is_some()
            {
                continue;
            }
            let clean = muqun_gateway::agents::ports::agent::without_gateway_prompt_wrappers(raw)
                .trim()
                .to_owned();
            let img_paths = parts::images::item_image_paths(self, &scope, item);
            if clean.is_empty() && img_paths.is_empty() {
                continue;
            }
            let mut attachments = Vec::new();
            for (idx, p) in img_paths.iter().enumerate() {
                let path_str = p.to_string_lossy().into_owned();
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "image.png".into());
                let size = std::fs::metadata(p).map(|m| m.len() as usize).unwrap_or(0);
                let marker = format!("[Image #{}]", idx + 1);
                let inline_index = clean.contains(&marker).then_some(idx + 1);
                let preview_path = p.is_file().then(|| path_str.clone());
                attachments.push(PromptHistoryAttachment {
                    path: path_str,
                    name,
                    size,
                    image: true,
                    inline_index,
                    preview_path,
                });
            }
            let candidate = PromptHistoryEntry {
                text: clean,
                attachments,
            };
            if from_timeline.last() != Some(&candidate) {
                from_timeline.push(candidate);
            }
        }
        if recorded.is_empty() {
            const MAX_HISTORY: usize = 50;
            if from_timeline.len() > MAX_HISTORY {
                from_timeline.drain(0..from_timeline.len() - MAX_HISTORY);
            }
            return from_timeline;
        }
        // Append recorded entries that aren't already identical at the tail of timeline history.
        for entry in recorded {
            let already_recent = from_timeline.iter().rev().take(4).any(|existing| {
                existing.text == entry.text && existing.attachments.len() == entry.attachments.len()
            });
            if already_recent {
                // Prefer `recorded` attachment metadata (carries exact local preview/staged info).
                if let Some(pos) = from_timeline
                    .iter()
                    .rposition(|existing| existing.text == entry.text)
                {
                    from_timeline[pos] = entry;
                }
            } else {
                from_timeline.push(entry);
            }
        }
        const MAX_HISTORY: usize = 50;
        if from_timeline.len() > MAX_HISTORY {
            from_timeline.drain(0..from_timeline.len() - MAX_HISTORY);
        }
        from_timeline
    }

    /// Build a [`crate::config::PromptHistoryEntry`] from a draft editor and its staged files.
    pub fn build_prompt_history_entry(
        &self,
        draft: &TextEdit,
        staged: &[crate::model::compose::StagedFile],
    ) -> Option<crate::config::PromptHistoryEntry> {
        use crate::config::{PromptHistoryAttachment, PromptHistoryEntry};
        let t = draft.text.trim().to_owned();
        if t.is_empty() && staged.is_empty() {
            return None;
        }
        let pill_tokens: Vec<u64> = draft
            .pills()
            .filter_map(|(_, id)| id.strip_prefix("image:")?.parse::<u64>().ok())
            .collect();
        let unpilled_images = staged
            .iter()
            .filter(|f| f.image && f.draft_token.is_none())
            .count();
        let mut attachments = Vec::with_capacity(staged.len());
        for file in staged {
            let inline_index = file.draft_token.and_then(|tok| {
                pill_tokens
                    .iter()
                    .position(|&p| p == tok)
                    .map(|pos| unpilled_images + pos + 1)
            });
            let preview_path = file
                .draft_token
                .and_then(|tok| self.pending_image_previews.get(&tok))
                .filter(|p| p.is_file())
                .map(|p| p.to_string_lossy().into_owned())
                .or_else(|| {
                    std::path::Path::new(&file.path)
                        .is_file()
                        .then(|| file.path.clone())
                });
            attachments.push(PromptHistoryAttachment {
                path: file.path.clone(),
                name: file.name.clone(),
                size: file.size,
                image: file.image,
                inline_index,
                preview_path,
            });
        }
        Some(PromptHistoryEntry {
            text: t,
            attachments,
        })
    }

    /// Record a submitted prompt (with any attached images/files) into `scope`'s history.
    pub fn record_prompt_history_for_scope(
        &mut self,
        scope: &str,
        entry: crate::config::PromptHistoryEntry,
    ) {
        const MAX_PROMPT_HISTORY: usize = 50;
        if scope.trim().is_empty() || (entry.text.trim().is_empty() && entry.attachments.is_empty())
        {
            return;
        }
        let list = self
            .session_prompt_history
            .entry(scope.to_owned())
            .or_default();
        if list.last() != Some(&entry) {
            list.push(entry);
            if list.len() > MAX_PROMPT_HISTORY {
                let drop_count = list.len() - MAX_PROMPT_HISTORY;
                list.drain(0..drop_count);
            }
            let snapshot = list.clone();
            self.edit(ConfigEdit::SessionPromptHistory {
                scope: scope.to_owned(),
                entries: snapshot,
            });
        }
        self.prompt_history_cursors.remove(scope);
        self.prompt_history_stashes.remove(scope);
    }

    /// Record a plain-text prompt into the active session's history.
    pub fn record_prompt_history(&mut self, text: &str) {
        let t = text.trim();
        if t.is_empty() {
            return;
        }
        let scope = self.active_prompt_history_scope();
        self.record_prompt_history_for_scope(
            &scope,
            crate::config::PromptHistoryEntry::text_only(t),
        );
    }

    /// Record the current composer draft + staged attachments for `slot` into `target_scope`.
    pub fn record_slot_prompt_history(&mut self, slot: Slot, target_scope: Option<&str>) {
        let (draft_clone, staged_clone) = match slot {
            Slot::Session => (self.draft.clone(), self.staged.clone()),
            Slot::Start => (self.start_draft.clone(), self.start_staged.clone()),
        };
        let Some(entry) = self.build_prompt_history_entry(&draft_clone, &staged_clone) else {
            return;
        };
        let scope = target_scope
            .map(str::to_owned)
            .unwrap_or_else(|| self.prompt_history_scope_for(slot));
        self.record_prompt_history_for_scope(&scope, entry.clone());
        if slot == Slot::Start && scope != "__start__" {
            self.record_prompt_history_for_scope("__start__", entry);
        }
    }

    /// Apply a recalled [`crate::config::PromptHistoryEntry`] into `slot`,
    /// restoring inline `[Image #N]` pills, staged attachments, and image previews.
    pub fn apply_prompt_history_entry(
        &mut self,
        slot: Slot,
        entry: &crate::config::PromptHistoryEntry,
    ) {
        let mut edit = TextEdit::new(entry.text.clone());
        let mut staged = Vec::with_capacity(entry.attachments.len());
        let mut pill_replacements: Vec<(usize, usize, u64, String)> = Vec::new();

        for att in &entry.attachments {
            if att.image {
                if let Some(idx) = att.inline_index {
                    let label = format!("[Image #{idx}]");
                    // Locate matching `[Image #N]` in `edit.text` not already claimed.
                    let mut search_from = 0usize;
                    let mut matched_range = None;
                    while let Some(rel) = edit.text[search_from..].find(&label) {
                        let start = search_from + rel;
                        let end = start + label.len();
                        let overlaps = pill_replacements
                            .iter()
                            .any(|&(s, e, _, _)| start < e && s < end);
                        if !overlaps {
                            matched_range = Some((start, end));
                            break;
                        }
                        search_from = end;
                    }
                    if let Some((start, end)) = matched_range {
                        let tok = self.next_token;
                        self.next_token += 1;
                        if let Some(preview) = att
                            .preview_path
                            .as_deref()
                            .map(std::path::PathBuf::from)
                            .filter(|p| p.is_file())
                            .or_else(|| {
                                let p = std::path::PathBuf::from(&att.path);
                                p.is_file().then_some(p)
                            })
                        {
                            self.pending_image_previews.insert(tok, preview);
                        }
                        pill_replacements.push((start, end, tok, label));
                        staged.push(crate::model::compose::StagedFile {
                            draft_token: Some(tok),
                            path: att.path.clone(),
                            name: att.name.clone(),
                            size: att.size,
                            image: true,
                        });
                        continue;
                    }
                }
            }
            staged.push(crate::model::compose::StagedFile {
                draft_token: None,
                path: att.path.clone(),
                name: att.name.clone(),
                size: att.size,
                image: att.image,
            });
        }

        pill_replacements.sort_by_key(|&(start, _, _, _)| start);
        for (start, end, tok, label) in pill_replacements.into_iter().rev() {
            edit.replace_with_pill(start..end, format!("image:{tok}"), &label);
        }
        let end_caret = edit.text.len();
        edit.set_caret(end_caret);

        match slot {
            Slot::Session => {
                edit.focused = self.draft.focused;
                self.draft = edit;
                self.staged = staged;
            }
            Slot::Start => {
                edit.focused = self.start_draft.focused;
                self.start_draft = edit;
                self.start_staged = staged;
            }
        }
        composer::ensure_mention_pills(self, slot);
        composer::sync_composer_images(self, slot, None);
        let snap = match slot {
            Slot::Session => &self.draft,
            Slot::Start => &self.start_draft,
        };
        self.draft_snap = snap.text.clone();
        self.draft_snap_caret = snap.range().1;
    }

    fn stash_current_draft_for_history(&mut self, slot: Slot, scope: &str) {
        let (draft, staged) = match slot {
            Slot::Session => (self.draft.clone(), self.staged.clone()),
            Slot::Start => (self.start_draft.clone(), self.start_staged.clone()),
        };
        let previews: Vec<(u64, PathBuf)> = staged
            .iter()
            .filter_map(|f| {
                let tok = f.draft_token?;
                let path = self.pending_image_previews.get(&tok)?.clone();
                Some((tok, path))
            })
            .collect();
        self.prompt_history_stashes.insert(
            scope.to_owned(),
            PromptDraftStash {
                draft,
                staged,
                previews,
            },
        );
    }

    fn restore_stashed_draft_from_history(&mut self, slot: Slot, stash: PromptDraftStash) {
        for (tok, path) in stash.previews {
            self.pending_image_previews.insert(tok, path);
        }
        let mut draft = stash.draft;
        let len = draft.text.len();
        draft.set_caret(len);
        match slot {
            Slot::Session => {
                draft.focused = self.draft.focused;
                self.draft = draft;
                self.staged = stash.staged;
            }
            Slot::Start => {
                draft.focused = self.start_draft.focused;
                self.start_draft = draft;
                self.start_staged = stash.staged;
            }
        }
        let snap = match slot {
            Slot::Session => &self.draft,
            Slot::Start => &self.start_draft,
        };
        self.draft_snap = snap.text.clone();
        self.draft_snap_caret = snap.range().1;
    }

    /// Navigate backward in prompt history (Up arrow) for `slot`.
    pub fn prompt_history_prev_for(&mut self, slot: Slot) -> bool {
        let entries = self.prompt_history_entries_for(slot);
        if entries.is_empty() {
            return false;
        }
        let scope = self.prompt_history_scope_for(slot);
        let current_cursor = self.prompt_history_cursors.get(&scope).copied();
        let new_cursor = match current_cursor {
            None => {
                self.stash_current_draft_for_history(slot, &scope);
                entries.len() - 1
            }
            Some(0) => 0,
            Some(idx) => idx.min(entries.len() - 1).saturating_sub(1),
        };
        self.prompt_history_cursors.insert(scope, new_cursor);
        let entry = entries[new_cursor].clone();
        self.apply_prompt_history_entry(slot, &entry);
        true
    }

    /// Navigate backward in prompt history (Up arrow) for the active session slot.
    pub fn prompt_history_prev(&mut self) -> bool {
        let slot = if self.mode == Mode::Session {
            Slot::Session
        } else {
            Slot::Start
        };
        self.prompt_history_prev_for(slot)
    }

    /// Navigate forward in prompt history (Down arrow) for `slot`.
    pub fn prompt_history_next_for(&mut self, slot: Slot) -> bool {
        let entries = self.prompt_history_entries_for(slot);
        let scope = self.prompt_history_scope_for(slot);
        let Some(idx) = self.prompt_history_cursors.get(&scope).copied() else {
            return false;
        };
        if idx + 1 < entries.len() {
            let new_cursor = idx + 1;
            self.prompt_history_cursors.insert(scope, new_cursor);
            let entry = entries[new_cursor].clone();
            self.apply_prompt_history_entry(slot, &entry);
            true
        } else {
            self.prompt_history_cursors.remove(&scope);
            if let Some(stash) = self.prompt_history_stashes.remove(&scope) {
                self.restore_stashed_draft_from_history(slot, stash);
            } else {
                self.apply_prompt_history_entry(
                    slot,
                    &crate::config::PromptHistoryEntry::text_only(""),
                );
            }
            true
        }
    }

    /// Navigate forward in prompt history (Down arrow) for the active session slot.
    pub fn prompt_history_next(&mut self) -> bool {
        let slot = if self.mode == Mode::Session {
            Slot::Session
        } else {
            Slot::Start
        };
        self.prompt_history_next_for(slot)
    }

    /// Commit an active prompt history recall when the user edits the recalled
    /// draft (keeps the recalled text and attached images instead of reverting).
    pub fn commit_prompt_history_recall(&mut self, slot: Slot) {
        let scope = self.prompt_history_scope_for(slot);
        self.prompt_history_cursors.remove(&scope);
        self.prompt_history_stashes.remove(&scope);
    }

    /// Cancel prompt history navigation (Escape), restoring the stashed unsent draft and attachments.
    pub fn reset_prompt_history_cursor_for(&mut self, slot: Slot) {
        let scope = self.prompt_history_scope_for(slot);
        self.prompt_history_cursors.remove(&scope);
        if let Some(stash) = self.prompt_history_stashes.remove(&scope) {
            self.restore_stashed_draft_from_history(slot, stash);
        }
    }

    /// Cancel prompt history navigation (Escape) on the active composer slot.
    pub fn reset_prompt_history_cursor(&mut self) {
        let slot = if self.mode == Mode::Session {
            Slot::Session
        } else {
            Slot::Start
        };
        self.reset_prompt_history_cursor_for(slot);
    }

    /// Quote a block of text into the active composer draft.
    pub fn quote_to_composer(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let quoted: Vec<String> = trimmed.lines().map(|l| format!("> {l}")).collect();
        let block = format!("{}\n\n", quoted.join("\n"));
        let mut cur = self.draft.text.clone();
        if !cur.is_empty() && !cur.ends_with("\n\n") {
            if cur.ends_with('\n') {
                cur.push('\n');
            } else {
                cur.push_str("\n\n");
            }
        }
        cur.push_str(&block);
        let len = cur.len();
        self.draft = composer::fresh(cur);
        self.draft.set_caret(len);
        self.draft.focused = true;
    }

    /// Append or insert text into the active composer (`draft` or `start_draft`) and focus it.
    pub fn insert_into_composer(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.mode == Mode::Home && self.selected.is_none() {
            let mut cur = self.start_draft.text.clone();
            if !cur.is_empty() && !cur.ends_with('\n') && !cur.ends_with(' ') {
                cur.push('\n');
            }
            cur.push_str(trimmed);
            let len = cur.len();
            self.start_draft = composer::fresh(cur);
            self.start_draft.set_caret(len);
            self.start_draft.focused = true;
            self.quick_notes_edit.focused = false;
            self.term.sink.focused = false;
            self.persist_draft(Slot::Start);
        } else {
            let mut cur = self.draft.text.clone();
            if !cur.is_empty() && !cur.ends_with('\n') && !cur.ends_with(' ') {
                cur.push('\n');
            }
            cur.push_str(trimmed);
            let len = cur.len();
            self.draft = composer::fresh(cur);
            self.draft.set_caret(len);
            self.draft.focused = true;
            self.quick_notes_edit.focused = false;
            self.term.sink.focused = false;
            self.persist_draft(Slot::Session);
        }
    }

    /// Insert the current Quick Notes scratchpad content into the composer and focus the composer.
    pub fn insert_quick_notes_into_composer(&mut self) {
        let notes = if !self.quick_notes_edit.text.trim().is_empty() {
            self.quick_notes_edit.text.clone()
        } else {
            self.quick_notes
                .values()
                .find(|v| !v.trim().is_empty())
                .cloned()
                .unwrap_or_default()
        };
        if notes.trim().is_empty() {
            return;
        }
        self.insert_into_composer(&notes);
        if self.active_plugin_page.as_deref() == Some("quicknotes") {
            self.release_plugin_page();
        }
        self.notify(
            ToastLevel::Success,
            copy::tr_ref(self.cfg.general.language, "Inserted notes into composer"),
            None,
        );
    }

    /// Clear the Quick Notes scratchpad editor and stored tile buffers.
    pub fn clear_quick_notes(&mut self) {
        self.quick_notes_edit = TextEdit::new("");
        self.quick_notes.clear();
    }

    /// Probe the plugin runtime (`bun`) and refresh `runtime_statuses`.
    pub fn refresh_runtimes(&mut self) {
        self.runtime_statuses = crate::platform::plugin_runtimes();
        self.send(Command::ProbeRuntimes);
    }

    pub fn change_plugin_package(&mut self, op: crate::plugin::packages::Operation) {
        if self.plugin_packages.busy() {
            return;
        }
        if !self.runtime_statuses.iter().any(|status| {
            status.kind == muqun_gateway::platform::runtimes::RuntimeKind::Bun && status.available
        }) {
            self.toast(
                "Bun is required",
                Some("Choose Install Bun in Settings → Plugins to continue.".into()),
            );
            return;
        }
        let Some(request) = self.plugin_packages.start(op.clone()) else {
            return;
        };
        let reserved = self
            .plugins
            .all()
            .into_iter()
            .filter(|p| !self.plugins.managed_versions.contains_key(p.id()))
            .map(|p| p.id().to_owned())
            .collect();
        self.send(Command::PluginPackage(request, op, reserved));
    }

    /// Trigger background installation or update of the managed plugin runtime (`bun`).
    pub fn install_managed_runtime(
        &mut self,
        kind: muqun_gateway::platform::runtimes::RuntimeKind,
    ) {
        if !self.runtime_installing.insert(kind) {
            return;
        }
        self.notify(
            ToastLevel::Info,
            format!("Installing managed {} runtime…", kind.display_name()),
            None,
        );
        self.send(Command::InstallManagedRuntime(kind));
    }

    /// Toggle floating in-session timeline search (Ctrl+F).
    pub fn toggle_timeline_search(&mut self) {
        self.timeline_search.active = !self.timeline_search.active;
        if self.timeline_search.active {
            self.timeline_search.query.focused = true;
            if let Some(asid) = self.selected.clone() {
                self.update_timeline_search_matches(&asid);
            }
        }
    }

    /// Close floating in-session timeline search.
    pub fn close_timeline_search(&mut self) {
        self.timeline_search.active = false;
        self.timeline_search.matches.clear();
        self.timeline_search.active_index = 0;
        if self.mode == Mode::Session {
            self.draft.focused = true;
        }
    }

    /// Update matching items in the current session for the timeline search query.
    pub fn update_timeline_search_matches(&mut self, asid: &str) {
        let q = self.timeline_search.query.text.trim();
        let contains = |text: &str| rune_kit::search::Fold::default().contains(text, q);
        let prose_matches = |text: &str| {
            !rune_kit::markdown::find(
                text,
                q,
                rune_kit::markdown::Case::Folded(Default::default()),
            )
            .is_empty()
        };
        self.timeline_search.matches.clear();
        self.timeline_search.active_index = 0;
        if q.is_empty() {
            return;
        }
        if let Some(tl) = self.timelines.get(asid) {
            for item in &tl.items {
                let matches = match &item.part {
                    muqun_gateway::agents::AgentPart::Text { text, .. } => prose_matches(text),
                    muqun_gateway::agents::AgentPart::Reasoning { text, .. } => prose_matches(text),
                    muqun_gateway::agents::AgentPart::Tool(tool) => {
                        contains(&tool.name)
                            || tool.title.as_ref().is_some_and(|t| contains(t))
                            || contains(&tool.input.to_string())
                            || tool
                                .output
                                .as_ref()
                                .is_some_and(|o| contains(&o.to_string()))
                    }
                    muqun_gateway::agents::AgentPart::Shell {
                        command, output, ..
                    } => contains(command) || output.as_ref().is_some_and(|text| contains(text)),
                    muqun_gateway::agents::AgentPart::Diff { file, diff } => {
                        contains(file) || contains(diff)
                    }
                    muqun_gateway::agents::AgentPart::Status { text } => contains(text),
                    muqun_gateway::agents::AgentPart::Synthetic { text, description } => {
                        contains(text) || description.as_ref().is_some_and(|d| contains(d))
                    }
                    muqun_gateway::agents::AgentPart::System { text, description } => {
                        contains(text) || description.as_ref().is_some_and(|d| contains(d))
                    }
                    muqun_gateway::agents::AgentPart::ToolGroup(group) => {
                        let item_matches =
                            |child: &muqun_gateway::agents::TimelineItem| match &child.part {
                                muqun_gateway::agents::AgentPart::Reasoning { text, .. } => {
                                    prose_matches(text)
                                }
                                muqun_gateway::agents::AgentPart::Tool(tool) => {
                                    contains(&tool.name)
                                        || tool.title.as_ref().is_some_and(|t| contains(t))
                                        || contains(&tool.input.to_string())
                                        || tool
                                            .output
                                            .as_ref()
                                            .is_some_and(|o| contains(&o.to_string()))
                                }
                                muqun_gateway::agents::AgentPart::Shell {
                                    command, output, ..
                                } => {
                                    contains(command)
                                        || output.as_ref().is_some_and(|text| contains(text))
                                }
                                muqun_gateway::agents::AgentPart::Diff { file, diff } => {
                                    contains(file) || contains(diff)
                                }
                                _ => false,
                            };
                        group.single_item.as_deref().is_some_and(item_matches)
                            || group.latest.as_deref().is_some_and(item_matches)
                            || group.surfaced.iter().any(item_matches)
                            || tl
                                .expanded_groups
                                .get(&group.group_id)
                                .is_some_and(|list| list.iter().any(item_matches))
                    }
                    _ => false,
                };
                if matches {
                    self.timeline_search.matches.push(item.id.clone());
                }
            }
        }
    }

    /// Jump to current active timeline search match.
    pub fn timeline_search_jump_to_current(&mut self, tx: &mut rune::Tx) {
        let Some(asid) = self.selected.clone() else {
            return;
        };
        if self.timeline_search.matches.is_empty() {
            return;
        }
        let idx = self.timeline_search.active_index % self.timeline_search.matches.len();
        let key = self.timeline_search.matches[idx].clone();
        if let Some(tl) = self.timelines.get_mut(&asid) {
            let row_key = search::locate(tl, &key, "").unwrap_or_else(|| key.clone());
            if row_key != key && !tl.is_open(&row_key, false) {
                tl.flip(&row_key);
            }
            if !tl.is_open(&key, false) {
                tl.flip(&key);
            }
            tx.scroll_center_in(format!("feed-{asid}"), row_key.clone());
            tl.selected = Some(key);
            tl.flash = Some((row_key, std::time::Instant::now()));
            tl.rev += 1;
        }
        tx.wake_after(std::time::Duration::from_millis(800));
    }

    /// Jump to next timeline search match.
    pub fn timeline_search_next(&mut self, tx: &mut rune::Tx) {
        if self.timeline_search.matches.is_empty() {
            return;
        }
        self.timeline_search.active_index =
            (self.timeline_search.active_index + 1) % self.timeline_search.matches.len();
        self.timeline_search_jump_to_current(tx);
    }

    /// Jump to previous timeline search match.
    pub fn timeline_search_prev(&mut self, tx: &mut rune::Tx) {
        if self.timeline_search.matches.is_empty() {
            return;
        }
        if self.timeline_search.active_index == 0 {
            self.timeline_search.active_index = self.timeline_search.matches.len() - 1;
        } else {
            self.timeline_search.active_index -= 1;
        }
        self.timeline_search_jump_to_current(tx);
    }

    pub fn refresh_agent_account_limits(&mut self, agent: &str, force: bool) {
        if !self.agents.iter().any(|a| {
            a.id == agent
                && a.features.extra.get("accountLimits") == Some(&serde_json::Value::Bool(true))
        }) {
            return;
        }
        self.account_limits_loading.insert(agent.to_string());
        self.send(Command::LoadAccountLimits {
            agent: agent.to_string(),
            refresh: force,
        });
    }

    pub fn refresh_account_limits(&mut self, force: bool) {
        let agents: Vec<String> = self
            .agents
            .iter()
            .filter(|a| {
                a.features.extra.get("accountLimits") == Some(&serde_json::Value::Bool(true))
            })
            .map(|a| a.id.clone())
            .collect();
        for agent in agents {
            self.account_limits_loading.insert(agent.clone());
            self.send(Command::LoadAccountLimits {
                agent,
                refresh: force,
            });
        }
    }

    pub fn refresh_mcp_upstreams(&mut self) {
        if self.current_computer() == "all" {
            self.mcp_hub.loading = false;
            self.mcp_hub.error = None;
            return;
        }
        self.mcp_hub.loading = true;
        self.mcp_hub.error = None;
        self.send(Command::LoadMcpUpstreams);
    }

    /// Whether the Diff plugin is enabled and the inline changes view is open.
    pub fn diff_view_open(&self) -> bool {
        self.show_diff && self.plugins.is_active("diff", &self.cfg.plugins_disabled)
    }

    /// Open or close the inline changes view, gated on the Diff plugin.
    pub fn set_show_diff(&mut self, open: bool) {
        if open && !self.plugins.is_active("diff", &self.cfg.plugins_disabled) {
            self.show_diff = false;
            return;
        }
        self.show_diff = open;
    }

    /// Toggle the inline changes view when the Diff plugin is enabled.
    pub fn toggle_diff_view(&mut self) {
        let next = !self.diff_view_open();
        self.set_show_diff(next);
    }

    pub fn go(&mut self, mode: Mode) {
        if !self.plugins.mode_enabled(mode, &self.cfg.plugins_disabled) {
            return;
        }
        self.release_plugin_page();
        if mode != Mode::Home {
            self.home_pointer = [0.0, 0.0];
        }
        self.mode = mode;
        composer::restore_attachments(self);
        match mode {
            Mode::Tasks => self.send(Command::RefreshTasks),
            Mode::Mao => orchestration::request_gateway_sync(self),
            Mode::Home => {
                self.send(Command::LoadProjects {
                    agent: self.start_agent.clone(),
                });
                self.refresh_start_catalog();
                self.send(Command::Compose(
                    crate::model::compose::ComposeCommand::ListPeers,
                ));
            }
            Mode::Settings => {
                let tab = self.settings_tab;
                settings::open(self, tab);
                if tab != SettingsTab::Agents {
                    self.refresh_account_limits(false);
                }
                if tab != SettingsTab::Themes {
                    self.send(Command::ThemeRefresh);
                }
                if tab != SettingsTab::Storage {
                    self.send(Command::ScanStorage);
                }
            }
            _ => {}
        }
        self.sync_tray();
    }

    pub fn open_settings(&mut self, tab: SettingsTab) {
        self.settings_tab = tab;
        if self.mode == Mode::Settings {
            settings::open(self, tab);
        } else {
            self.go(Mode::Settings);
        }
    }

    /// Ask for the start page's catalogue (models, modes) and branch list
    /// for the chosen agent and folder. Called when either is picked, not on
    /// every keystroke of the folder field.
    pub fn refresh_start_catalog(&mut self) {
        use crate::model::compose::ComposeCommand as C;
        if self.start_agent.is_empty() {
            return;
        }
        let cwd = self.start_cwd.text.trim().to_string();
        let directory = (!cwd.is_empty()).then(|| cwd.clone());
        self.start_catalog_failed = false;
        self.start_catalog_request = self.next_token;
        self.next_token += 1;
        self.send(Command::Compose(C::Catalog {
            request: self.start_catalog_request,
            agent: self.start_agent.clone(),
            directory,
            asid: None,
        }));
        if !cwd.is_empty() {
            self.send(Command::Compose(C::Branch { cwd: cwd.clone() }));
            self.send(Command::WarmAgent {
                agent: self.start_agent.clone(),
                directory: Some(cwd),
                auto_approve: orchestration::is_start_enabled(self),
            });
        }
    }

    /// The draft key of the composer being typed in.
    pub fn draft_key(&self, slot: Slot) -> Option<String> {
        match slot {
            Slot::Start => Some(crate::config::START_DRAFT.to_string()),
            Slot::Session => self
                .selected
                .as_deref()
                .map(|asid| self.session_draft_key_on(&self.active_session_computer(), asid)),
        }
    }

    pub(crate) fn session_draft_key_on(&self, computer: &str, asid: &str) -> String {
        let computer = crate::config::normalize_active_computer(computer);
        if computer == "local" {
            asid.to_owned()
        } else {
            format!("computer:{computer}:{asid}")
        }
    }

    pub(crate) fn session_draft_key(&self, asid: &str) -> String {
        let computer = self
            .computer_of_session(asid)
            .unwrap_or_else(|| self.current_computer().to_string());
        self.session_draft_key_on(&computer, asid)
    }

    /// Remember the unsent text of a composer (the config store writes it
    /// out after a quiet moment). Does nothing when it has not changed.
    pub fn persist_draft(&mut self, slot: Slot) {
        let Some(key) = self.draft_key(slot) else {
            return;
        };
        let text = match slot {
            Slot::Start => self.start_draft.text.clone(),
            Slot::Session => self.draft.text.clone(),
        };
        if slot == Slot::Session {
            self.persist_shared_draft(&key, &text);
        }
        let stored = self.cfg.general.drafts.get(&key).map_or("", String::as_str);
        if stored != text {
            self.edit(ConfigEdit::Draft { key, text });
        }
    }

    /// Put the remembered draft of `asid` in the session composer.
    fn load_draft_on(&mut self, computer: &str, asid: &str) {
        self.track_shared_draft(computer, asid);
        let text = self
            .cfg
            .general
            .drafts
            .get(&self.session_draft_key_on(computer, asid))
            .cloned()
            .unwrap_or_default();
        let text = self
            .cfg
            .general
            .shared_drafts
            .get(&self.session_draft_key_on(computer, asid))
            .map(|d| d.text().to_owned())
            .unwrap_or(text);
        let files = self
            .cfg
            .general
            .shared_drafts
            .get(&self.session_draft_key_on(computer, asid))
            .map(|d| d.attachments().to_vec())
            .unwrap_or_default();
        (self.draft, self.staged) =
            session_drafts::restore_content(&text, &files, &mut self.next_token);
        if !self.term.sink.focused {
            self.draft.focused = true;
        }
    }

    /// Keep the right-hand panes within the window beside the sidebar
    /// (`panes.rs`). Whether a width changed.
    fn fit_panes(&mut self) -> bool {
        let window = self.fits.window;
        if window <= 0.0 {
            return false;
        }
        let max = panes::right_max(window, self.sidebar.shown_width());
        let f = &mut self.fits;
        let term = f.term.apply(&mut self.term.pane, max);
        let inspect = f.inspect.apply(&mut self.inspect_pane, max);
        let right = f.right.apply(&mut self.right, max);
        term | inspect | right
    }

    /// Save the panes' widths when they changed (a drag, a double-click
    /// reset). Waits for a drag in progress to end.
    pub fn persist_layout(&mut self) {
        if self.sidebar.is_resizing() || self.right.is_resizing() || self.term.pane.is_resizing() {
            LAYOUT_DIRTY.store(true, Ordering::Release);
            return;
        }
        let sidebar = self.sidebar.width();
        let right = self.fits.right.chosen(&self.right);
        if (sidebar - self.cfg.ui.sidebar_width).abs() >= 1.0 {
            self.edit(ConfigEdit::SidebarWidth(sidebar));
        }
        if (right - self.cfg.ui.right_width).abs() >= 1.0 {
            self.edit(ConfigEdit::RightWidth(right));
        }
        let terminal = self.fits.term.chosen(&self.term.pane);
        if (terminal - self.cfg.ui.terminal_width).abs() >= 1.0 {
            self.edit(ConfigEdit::TerminalWidth(terminal));
        }
    }

    /// Resolve the root session id for `asid` so the Session Tree always loads
    /// the full Root → Parent → Siblings → Children hierarchy even when viewing a child.
    pub fn session_tree_root_id<'a>(&'a self, asid: &'a str) -> &'a str {
        if let Some(root) = self.sidebar_root(asid) {
            return root;
        }
        let mut current = asid;
        let mut visited = HashSet::new();
        while visited.insert(current) {
            let next = self
                .session_by_id(current)
                .and_then(|info| {
                    info.parent_id
                        .as_deref()
                        .or_else(|| info.fork.as_ref().map(|f| f.session_id.as_str()))
                })
                .map(str::trim)
                .filter(|id| !id.is_empty() && *id != "null" && *id != current);
            match next {
                Some(parent) => current = parent,
                None => break,
            }
        }
        current
    }

    /// Ask the core for the complete session tree rooted above `asid`.
    pub fn refresh_session_tree_for(&mut self, asid: &str) {
        if asid.is_empty() {
            return;
        }
        let root = self.session_tree_root_id(asid).to_owned();
        if let Some(comp) = self
            .computer_of_session(&root)
            .or_else(|| self.computer_of_session(asid))
        {
            self.sync_session_computer(&comp, &root);
        }
        self.send(Command::LoadDescendants {
            asid: AgentSessionId(root),
        });
    }

    /// Ask the core for the complete session tree rooted above the panel target session.
    pub fn refresh_session_tree(&mut self) {
        let Some(current) = self.panel_target_asid().map(str::to_owned) else {
            return;
        };
        self.refresh_session_tree_for(&current);
    }

    pub fn descendants_for_session(&self, asid: &str) -> &[AgentSessionInfo] {
        let root = self.session_tree_root_id(asid);
        if let Some(list) = self.descendants_by_root.get(root) {
            return list;
        }
        if self.selected.as_deref() == Some(asid) {
            return &self.descendants;
        }
        &[]
    }

    pub fn git_panel_for(&self, asid: &str) -> &git_panel::GitPanelState {
        static EMPTY: std::sync::OnceLock<git_panel::GitPanelState> = std::sync::OnceLock::new();
        self.git_panels
            .get(asid)
            .unwrap_or_else(|| EMPTY.get_or_init(git_panel::GitPanelState::default))
    }

    pub fn git_panel_mut(&mut self, asid: &str) -> &mut git_panel::GitPanelState {
        let entry =
            self.git_panels
                .entry(asid.to_string())
                .or_insert_with(|| git_panel::GitPanelState {
                    target_asid: Some(asid.to_string()),
                    ..Default::default()
                });
        entry.target_asid = Some(asid.to_string());
        entry
    }

    pub(crate) fn index_repo_prs(&mut self, asid: &str, page: &crate::hub::GitPrsPage) {
        if !page.supported {
            return;
        }
        let mut repo_keys = Vec::new();
        if let Some(ref url) = page.repo_url {
            if !url.is_empty() {
                repo_keys.push(url.clone());
            }
        }
        if let Some(ov) = self.git_panels.get(asid).and_then(|p| p.overview.as_ref()) {
            if let Some(ref url) = ov.remote_url {
                if !url.is_empty() && !repo_keys.contains(url) {
                    repo_keys.push(url.clone());
                }
            }
            if let Some(ref top) = ov.toplevel {
                if !top.is_empty() && !repo_keys.contains(top) {
                    repo_keys.push(top.clone());
                }
            }
        }
        if let Some(info) = self.session_by_id(asid) {
            if let Some(ref git) = info.git_info {
                if let Some(ref url) = git.origin_url {
                    if !url.is_empty() && !repo_keys.contains(url) {
                        repo_keys.push(url.clone());
                    }
                }
                if let Some(ref root) = git.repo_root {
                    if !root.is_empty() && !repo_keys.contains(root) {
                        repo_keys.push(root.clone());
                    }
                }
            }
            if let Some(ref dir) = info.directory {
                if !dir.is_empty() && !repo_keys.contains(dir) {
                    repo_keys.push(dir.clone());
                }
            }
        }
        for key in repo_keys {
            for pr in &page.items {
                if pr.head_branch.is_empty() {
                    continue;
                }
                let entry_key = (key.clone(), pr.head_branch.clone());
                let replace = self
                    .repo_prs
                    .get(&entry_key)
                    .is_none_or(|prev| prev.state != "open" || pr.state == "open");
                if replace {
                    self.repo_prs.insert(entry_key, pr.clone());
                }
            }
        }
    }

    /// Standardized Git + worktree + PR context for a session, or `None` when
    /// the session's folder is not inside a Git repository.
    pub fn session_git(
        &self,
        computer: &str,
        info: &AgentSessionInfo,
    ) -> Option<ResolvedSessionGit> {
        let asid = info.asid.0.as_str();
        let panel = self.git_panels.get(asid);
        let overview = panel.and_then(|p| p.overview.as_ref());
        if let Some(ov) = overview {
            if !ov.is_repo {
                return None;
            }
        }

        let local_inspected = if info.git_info.is_none() && !Self::is_remote_computer_id(computer) {
            info.directory
                .as_deref()
                .filter(|d| std::path::Path::new(d).exists())
                .and_then(muqun_gateway::agents::domain::session::inspect_session_git_info)
        } else {
            None
        };
        let git_info = info.git_info.as_ref().or(local_inspected.as_ref());
        let branch_cache = info
            .directory
            .as_deref()
            .and_then(|d| self.branches.get(d))
            .filter(|b| b.current.is_some());

        let is_repo = overview.is_some_and(|ov| ov.is_repo)
            || git_info.is_some_and(|g| {
                g.repo_root.is_some() || g.branch.is_some() || g.sha.is_some() || g.detached
            })
            || branch_cache.is_some();
        if !is_repo {
            return None;
        }

        let repo_root = overview
            .and_then(|ov| ov.toplevel.clone())
            .or_else(|| git_info.and_then(|g| g.repo_root.clone()))
            .or_else(|| info.directory.clone());
        let repo_name = git_info
            .and_then(|g| g.repo_name.clone())
            .or_else(|| {
                repo_root
                    .as_deref()
                    .and_then(|p| std::path::Path::new(p).file_name())
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .filter(|n| !n.is_empty());
        let is_worktree = git_info.is_some_and(|g| g.is_worktree);
        let worktree = git_info.and_then(|g| g.worktree.clone());
        let detached = overview
            .map(|ov| ov.detached)
            .or_else(|| git_info.map(|g| g.detached))
            .unwrap_or(false);
        let branch = overview
            .and_then(|ov| ov.branch.clone())
            .or_else(|| branch_cache.and_then(|b| b.current.clone()))
            .or_else(|| git_info.and_then(|g| g.branch.clone()))
            .filter(|b| !b.is_empty());
        let sha = overview
            .and_then(|ov| ov.head.clone())
            .or_else(|| git_info.and_then(|g| g.sha.clone()))
            .filter(|s| !s.is_empty());
        let upstream = overview.and_then(|ov| ov.upstream.clone());
        let ahead = overview.map_or(0, |ov| ov.ahead);
        let behind = overview.map_or(0, |ov| ov.behind);
        let changed_files = overview.map_or(0, |ov| ov.changed_files);
        let remote_url = overview
            .and_then(|ov| ov.remote_url.clone())
            .or_else(|| branch_cache.and_then(|b| b.remote_url.clone()))
            .or_else(|| git_info.and_then(|g| g.origin_url.clone()))
            .filter(|u| !u.is_empty());
        let host = overview
            .and_then(|ov| ov.remote_host.clone())
            .or_else(|| git_info.and_then(|g| g.host.clone()))
            .or_else(|| {
                remote_url.as_deref().map(|u| {
                    match crate::model::compose::GitRemoteHost::detect(u) {
                        crate::model::compose::GitRemoteHost::GitHub => "github",
                        crate::model::compose::GitRemoteHost::GitLab => "gitlab",
                        crate::model::compose::GitRemoteHost::Gitea => "gitea",
                        crate::model::compose::GitRemoteHost::Bitbucket => "bitbucket",
                        crate::model::compose::GitRemoteHost::Remote => "remote",
                    }
                    .to_owned()
                })
            });

        let pull_request = branch.as_deref().and_then(|br| {
            if let Some(p) = panel {
                if let Some(pr) = p
                    .prs
                    .iter()
                    .find(|pr| pr.head_branch == br && pr.state == "open")
                    .or_else(|| p.prs.iter().find(|pr| pr.head_branch == br))
                {
                    return Some(ResolvedPrSummary::from_row(pr));
                }
            }
            for key in [
                remote_url.as_deref(),
                repo_root.as_deref(),
                info.directory.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(pr) = self.repo_prs.get(&(key.to_owned(), br.to_owned())) {
                    return Some(ResolvedPrSummary::from_row(pr));
                }
            }
            if let Some(g) = git_info {
                if let Some(number) = g.pr_number {
                    let url = g.pr_url.clone().or_else(|| {
                        remote_url.as_deref().map(|u| {
                            crate::model::compose::GitRemoteHost::detect(u).pr_detail_url(u, number)
                        })
                    })?;
                    return Some(ResolvedPrSummary {
                        number,
                        url,
                        state: g.pr_state.clone(),
                        title: None,
                        draft: g.pr_state.as_deref() == Some("draft"),
                    });
                }
            }
            if let (Some(number), Some(url_base)) = (
                muqun_gateway::platform::git_prs::pr_number_from_branch_name(br),
                remote_url.as_deref(),
            ) {
                let url = crate::model::compose::GitRemoteHost::detect(url_base)
                    .pr_detail_url(url_base, number);
                return Some(ResolvedPrSummary {
                    number,
                    url,
                    state: None,
                    title: None,
                    draft: false,
                });
            }
            None
        });

        Some(ResolvedSessionGit {
            repo_root,
            repo_name,
            branch,
            sha,
            worktree,
            is_worktree,
            upstream,
            ahead,
            behind,
            detached,
            changed_files,
            remote_url,
            host,
            pull_request,
        })
    }

    pub fn session_git_by_id(&self, asid: &str) -> Option<ResolvedSessionGit> {
        let info = self.session_by_id(asid)?;
        let comp = self
            .computer_of_session(asid)
            .unwrap_or_else(|| self.current_computer().to_owned());
        self.session_git(&comp, info)
    }

    pub fn is_session_git_repo(&self, asid: &str) -> bool {
        self.session_git_by_id(asid).is_some()
    }

    pub fn active_tile_inline_panel(&self) -> Option<TileInlinePanel> {
        self.tiles.get(self.focus).and_then(|t| t.inline_panel)
    }

    pub fn set_tile_inline_panel(&mut self, tile_idx: usize, panel: Option<TileInlinePanel>) {
        if tile_idx >= self.tiles.len() {
            return;
        }
        self.tiles[tile_idx].inline_panel = panel;
        let asid = self.tiles[tile_idx].asid.clone().or_else(|| {
            (tile_idx == self.focus)
                .then(|| self.selected.clone())
                .flatten()
        });
        if let (Some(panel), Some(asid)) = (panel, asid) {
            match panel {
                TileInlinePanel::Git => self.refresh_git_panel_for(&asid, false),
                TileInlinePanel::Activity => self.refresh_activity_panel_for(&asid),
            }
        }
    }

    pub fn toggle_tile_inline_panel(&mut self, tile_idx: usize, panel: TileInlinePanel) {
        if tile_idx >= self.tiles.len() {
            return;
        }
        let next = if self.tiles[tile_idx].inline_panel == Some(panel) {
            None
        } else {
            Some(panel)
        };
        self.set_tile_inline_panel(tile_idx, next);
    }

    /// Target session ID for the Git and Activity panels (respects Pin lock).
    pub fn panel_target_asid(&self) -> Option<&str> {
        if let PanelTarget::Pinned(ref pinned) = self.panel_target {
            if self.session_by_id(pinned).is_some() || self.tile_of(pinned).is_some() {
                return Some(pinned.as_str());
            }
        }
        self.selected.as_deref().or_else(|| {
            self.last_session_focus
                .as_ref()
                .map(|(_, asid)| asid.as_str())
                .filter(|asid| self.session_by_id(asid).is_some() || self.tile_of(asid).is_some())
        })
    }

    pub fn panel_target_session(&self) -> Option<&AgentSessionInfo> {
        self.panel_target_asid()
            .and_then(|asid| self.session_by_id(asid))
    }

    pub fn panel_target_computer(&self) -> String {
        self.panel_target_asid()
            .and_then(|asid| self.computer_of_session(asid))
            .unwrap_or_else(|| self.current_computer().to_string())
    }

    pub fn panel_target_is_remote(&self) -> bool {
        Self::is_remote_computer_id(&self.panel_target_computer())
    }

    pub fn queue_for_session(&self, asid: &str) -> &[InboxItem] {
        if self.selected.as_deref() == Some(asid) {
            return &self.queue;
        }
        if let Some(i) = self.tile_of(asid) {
            return &self.tiles[i].slot.queue;
        }
        &[]
    }

    pub fn panel_target_queue(&self) -> &[InboxItem] {
        match self.panel_target_asid() {
            Some(asid) => self.queue_for_session(asid),
            None => &[],
        }
    }

    pub fn toggle_queue_steer_for(&mut self, asid: &str, item_id: &str, next_steer: bool) {
        if self.selected.as_deref() == Some(asid) {
            if let Some(item) = self.queue.iter_mut().find(|x| x.id == item_id) {
                item.steer = next_steer;
            }
        } else if let Some(i) = self.tile_of(asid) {
            if let Some(item) = self.tiles[i]
                .slot
                .queue
                .iter_mut()
                .find(|x| x.id == item_id)
            {
                item.steer = next_steer;
            }
        }
    }

    pub fn remove_queue_item_for(&mut self, asid: &str, item_id: &str) {
        if self.selected.as_deref() == Some(asid) {
            self.queue.retain(|x| x.id != item_id);
        } else if let Some(i) = self.tile_of(asid) {
            self.tiles[i].slot.queue.retain(|x| x.id != item_id);
        }
    }

    /// Every open session tile as `(tile_index, asid, display_title)`.
    pub fn open_tile_sessions(&self) -> Vec<(usize, String, String)> {
        let mut out = Vec::new();
        for (idx, tile) in self.tiles.iter().enumerate() {
            let Some(asid) = tile.asid.as_deref() else {
                continue;
            };
            let title = self
                .session_by_id(asid)
                .map(|i| {
                    let t = i.title.trim();
                    if t.is_empty() {
                        "Untitled session".to_string()
                    } else {
                        t.to_string()
                    }
                })
                .unwrap_or_else(|| asid.to_string());
            out.push((idx, asid.to_string(), title));
        }
        if out.is_empty() {
            if let Some(asid) = self.selected.as_deref() {
                let title = self
                    .session_by_id(asid)
                    .map(|i| i.title.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| asid.to_string());
                out.push((0, asid.to_string(), title));
            }
        }
        out
    }

    pub fn set_panel_target(&mut self, target: PanelTarget) {
        if self.panel_target == target {
            return;
        }
        self.panel_target = target;
        self.refresh_active_right_panel();
    }

    pub fn toggle_panel_pin(&mut self) {
        match &self.panel_target {
            PanelTarget::Pinned(_) => self.set_panel_target(PanelTarget::FollowFocused),
            PanelTarget::FollowFocused => {
                if let Some(asid) = self.selected.clone() {
                    self.set_panel_target(PanelTarget::Pinned(asid));
                }
            }
        }
    }

    /// The catalog loaded for `asid` (focused session or a parked tile), if any.
    pub(super) fn catalog_for_session(&self, asid: &str) -> Option<&CatalogView> {
        if self.selected.as_deref() == Some(asid) {
            return self.catalog.as_deref();
        }
        if let Some(i) = self.tile_of(asid) {
            if let Some(view) = self.tiles[i].slot.catalog.as_deref() {
                return Some(view);
            }
        }
        self.catalog.as_deref()
    }

    /// Clear session-scoped panel state when switching sessions, tiles, or computers.
    fn reset_panel_session_state(&mut self, force_unpin: bool) {
        if force_unpin {
            self.panel_target = PanelTarget::FollowFocused;
            self.git_panels.clear();
            self.descendants_by_root.clear();
        } else if let PanelTarget::Pinned(ref pinned) = self.panel_target {
            if self.session_by_id(pinned).is_some() || self.tile_of(pinned).is_some() {
                return;
            }
            self.panel_target = PanelTarget::FollowFocused;
        }
        self.shells.clear();
        self.worktrees.clear();
        self.activity_panel.confirm = None;
        self.inspector_shells_expect = false;
        self.inspector_worktrees_expect = false;
    }

    pub fn request_git_prs(&mut self, asid: &str, page: u32, refresh: bool) {
        if asid.is_empty() {
            return;
        }
        let (state, author) = {
            let gp = self.git_panel_mut(asid);
            gp.pr_loading = true;
            if page <= 1 {
                gp.pr_page = 0;
                if refresh {
                    gp.prs.clear();
                }
            }
            (gp.pr_state.to_string(), gp.pr_author.to_string())
        };
        self.send(Command::VcsLoadPrs {
            asid: AgentSessionId(asid.to_string()),
            state,
            author,
            page: page.max(1),
            limit: git_panel::PRS_LIMIT,
            refresh,
        });
    }

    pub fn request_git_commits(&mut self, asid: &str, offset: usize) {
        if asid.is_empty() {
            return;
        }
        self.git_panel_mut(asid).commits_loading = true;
        self.send(Command::VcsLoadCommits {
            asid: AgentSessionId(asid.to_string()),
            offset,
            limit: git_panel::COMMITS_LIMIT,
        });
    }

    /// Refresh the Git Workbench state for a specific session `asid`.
    pub fn refresh_git_panel_for(&mut self, asid: &str, force_prs: bool) {
        let Some(info) = self.session_by_id(asid).cloned() else {
            return;
        };
        let (mode, should_load_prs, should_load_commits) = {
            let gp = self.git_panel_mut(asid);
            gp.overview_loading = true;
            (
                gp.diff_mode.as_str().to_string(),
                force_prs || (gp.pr_supported.is_none() && !gp.pr_loading),
                gp.active_tab == git_panel::GitPanelTab::Commits && !gp.commits_loading,
            )
        };
        self.send(Command::VcsLoadOverview {
            asid: info.asid.clone(),
            mode,
        });
        if should_load_prs {
            self.request_git_prs(asid, 1, force_prs);
        }
        if should_load_commits {
            self.request_git_commits(asid, 0);
        }
        if let Some(directory) = info.directory.clone() {
            self.inspector_worktrees_expect = true;
            self.send(Command::LoadWorktrees {
                agent: info.agent_id.clone(),
                directory: directory.clone(),
            });
            let remote = Self::is_remote_computer_id(
                &self
                    .computer_of_session(asid)
                    .unwrap_or_else(|| self.current_computer().to_string()),
            );
            if !remote {
                self.send(Command::Compose(
                    crate::model::compose::ComposeCommand::Branch { cwd: directory },
                ));
            }
        }
        self.send(Command::RefreshDiff(info.asid));
    }

    /// Refresh the Git Workbench panel for the target session (works local & remote).
    pub fn refresh_git_panel(&mut self, force_prs: bool) {
        if let Some(asid) = self.panel_target_asid().map(str::to_string) {
            self.refresh_git_panel_for(&asid, force_prs);
        }
    }

    /// Refresh the Activity panel state for a specific session `asid`.
    pub fn refresh_activity_panel_for(&mut self, asid: &str) {
        let Some(info) = self.session_by_id(asid).cloned() else {
            return;
        };
        self.refresh_session_tree_for(asid);
        if activity_panel::agent_supports_saved_permissions_for(self, asid) {
            self.send(Command::LoadSavedPermissions {
                asid: info.asid.clone(),
            });
        }
        if activity_panel::agent_supports_shells_for(self, asid) {
            self.inspector_shells_expect = true;
            self.send(Command::LoadShells {
                agent: info.agent_id.clone(),
                directory: info.directory.clone(),
            });
        }
    }

    /// Refresh the Activity panel (Session Tree + capability-gated Saved / Shells).
    pub fn refresh_activity_panel(&mut self) {
        if let Some(asid) = self.panel_target_asid().map(str::to_string) {
            self.refresh_activity_panel_for(&asid);
        }
    }

    /// Refresh whichever inline or standalone Git / Activity panels are visible.
    pub fn refresh_active_right_panel(&mut self) {
        let inline_targets: Vec<(String, TileInlinePanel)> = self
            .tiles
            .iter()
            .enumerate()
            .filter_map(|(idx, tile)| {
                let panel = tile.inline_panel?;
                let asid = tile
                    .asid
                    .clone()
                    .or_else(|| (idx == self.focus).then(|| self.selected.clone()).flatten())?;
                Some((asid, panel))
            })
            .collect();
        for (asid, panel) in inline_targets {
            match panel {
                TileInlinePanel::Git => self.refresh_git_panel_for(&asid, false),
                TileInlinePanel::Activity => self.refresh_activity_panel_for(&asid),
            }
        }
        let git_open = (self.right_open && self.active_plugin_drawer.as_deref() == Some("git"))
            || self.active_plugin_page.as_deref() == Some("git")
            || self.tile_of_plugin("git").is_some();
        let activity_open = (self.right_open
            && self.active_plugin_drawer.as_deref() == Some("activity"))
            || self.active_plugin_page.as_deref() == Some("activity")
            || self.tile_of_plugin("activity").is_some();
        if git_open {
            self.refresh_git_panel(false);
        }
        if activity_open {
            self.refresh_activity_panel();
        }
    }

    pub fn open_git_panel(&mut self) {
        if !crate::plugin::is_enabled("git", &self.cfg.plugins_disabled) {
            return;
        }
        if self.selected.is_some() {
            if self.mode != Mode::Session {
                self.go(Mode::Session);
            }
            if self.tiles.is_empty() {
                self.tiles.push(Tile::default());
                self.focus = 0;
            }
            self.set_tile_inline_panel(self.focus, Some(TileInlinePanel::Git));
        } else {
            self.open_plugin_drawer("git");
        }
    }

    pub fn toggle_git_panel(&mut self) {
        let _ = self.toggle_git_panel_inner();
    }

    fn toggle_git_panel_inner(&mut self) -> bool {
        if !crate::plugin::is_enabled("git", &self.cfg.plugins_disabled) {
            return false;
        }
        if self.mode == Mode::Session {
            if let Some(tab_idx) = self.lazygit_tab_of_tile(self.focus) {
                self.term_close_tab(tab_idx);
                return true;
            }
            if self.tile_of_plugin("git") == Some(self.focus) {
                self.close_tile(self.focus);
                return true;
            }
        }
        self.open_git_window_for_inner(None)
    }

    pub fn toggle_git_panel_tx(&mut self, tx: &mut rune::Tx) -> bool {
        let handled = self.toggle_git_panel_inner();
        if handled {
            self.sync_git_focus_tx(tx);
        }
        handled
    }

    pub fn open_git_window_for_tx(&mut self, target_asid: Option<&str>, tx: &mut rune::Tx) {
        if self.open_git_window_for_inner(target_asid) {
            self.sync_git_focus_tx(tx);
        }
    }

    fn sync_git_focus_tx(&self, tx: &mut rune::Tx) {
        if self.term.sink.focused {
            tx.focus("terminal-keys", false);
        } else if self.draft.focused {
            tx.focus("draft", false);
        }
    }

    /// Default spacious floating window rectangle for Git / `lazygit`.
    fn git_floating_rect(i: usize, stage: [f32; 2]) -> [f32; 4] {
        let sw = if stage[0] > 100.0 { stage[0] } else { 1120.0 };
        let sh = if stage[1] > 100.0 { stage[1] } else { 760.0 };
        let w = (sw * 0.74).clamp(520.0, (sw - 40.0).max(520.0));
        let h = (sh * 0.78).clamp(380.0, (sh - 40.0).max(380.0));
        let step = (i % 4) as f32 * 24.0;
        let x = (((sw - w) * 0.5) + step).clamp(16.0, (sw - w - 16.0).max(16.0));
        let y = (((sh - h) * 0.5) + step).clamp(16.0, (sh - h - 16.0).max(16.0));
        [x, y, w, h]
    }

    fn lazygit_tab_of_tile(&self, tile_idx: usize) -> Option<usize> {
        let tile = self.tiles.get(tile_idx)?;
        if !tile.is_terminal() {
            return None;
        }
        let tab_idx = tile.term_tab.unwrap_or(self.term.active_tab);
        let tab = self.term.tabs.get(tab_idx)?;
        self.term
            .lazygit_tabs
            .contains_key(&tab.id)
            .then_some(tab_idx)
    }

    /// Repository label for tile `i` when it hosts a dedicated `lazygit` tab.
    pub fn lazygit_tile_repo_label(&self, tile_idx: usize) -> Option<String> {
        let tab_idx = self.lazygit_tab_of_tile(tile_idx)?;
        let tab = self.term.tabs.get(tab_idx)?;
        let (_, cwd) = self.term.lazygit_tabs.get(&tab.id)?;
        let name = cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| cwd.display().to_string());
        Some(name)
    }

    fn find_lazygit_tile(
        &self,
        remote_computer: Option<&str>,
        cwd: &std::path::Path,
    ) -> Option<(usize, usize)> {
        for (tile_idx, tile) in self.tiles.iter().enumerate() {
            if !tile.is_terminal() {
                continue;
            }
            let tab_idx = tile.term_tab.unwrap_or(self.term.active_tab);
            let Some(tab) = self.term.tabs.get(tab_idx) else {
                continue;
            };
            if let Some((comp, tab_cwd)) = self.term.lazygit_tabs.get(&tab.id) {
                if comp.as_deref() == remote_computer && tab_cwd == cwd {
                    return Some((tile_idx, tab_idx));
                }
            }
        }
        None
    }

    /// Close any other popped floating `lazygit` windows so switching to a
    /// different split session and pressing `Leader + G` replaces the floating
    /// modal cleanly without stacking modals or exhausting `MAX_TILES`. Docked
    /// (`!tile.popped`) `lazygit` panes are preserved.
    fn close_other_popped_lazygit_windows(
        &mut self,
        keep_remote: Option<&str>,
        keep_cwd: &std::path::Path,
    ) {
        let stale_tab_ids: Vec<u64> = self
            .tiles
            .iter()
            .filter(|t| t.popped && t.is_terminal())
            .filter_map(|t| {
                let tab_idx = t.term_tab.unwrap_or(self.term.active_tab);
                let tab = self.term.tabs.get(tab_idx)?;
                let (comp, tab_cwd) = self.term.lazygit_tabs.get(&tab.id)?;
                (comp.as_deref() != keep_remote || tab_cwd != keep_cwd).then_some(tab.id)
            })
            .collect();
        for tab_id in stale_tab_ids {
            if let Some(idx) = self.term.tabs.iter().position(|t| t.id == tab_id) {
                self.term_close_tab(idx);
            }
        }
    }

    /// The `(computer, asid)` of the currently active agent session (in single
    /// session or split view). Returns `None` on `Mode::Home`.
    pub fn active_git_session(&self) -> Option<(String, String)> {
        if self.mode == Mode::Home {
            return None;
        }
        if self.mode == Mode::Session {
            if let Some(tile) = self.tiles.get(self.focus) {
                if let Some(asid) = tile.asid.as_deref() {
                    return Some((self.tile_computer(self.focus), asid.to_owned()));
                }
            }
            if !self.in_split() {
                if let Some(asid) = self.selected.as_deref() {
                    return Some((self.active_session_computer(), asid.to_owned()));
                }
            }
            if let Some((comp, asid)) = &self.last_session_focus {
                if self.tiles.iter().enumerate().any(|(j, t)| {
                    t.asid.as_deref() == Some(asid.as_str()) && self.tile_computer(j) == *comp
                }) {
                    return Some((comp.clone(), asid.clone()));
                }
            }
            for (j, tile) in self.tiles.iter().enumerate() {
                if let Some(asid) = tile.asid.as_deref() {
                    return Some((self.tile_computer(j), asid.to_owned()));
                }
            }
        }
        if let Some(asid) = self.selected.as_deref() {
            let comp = self
                .computer_of_session(asid)
                .unwrap_or_else(|| self.current_computer().to_owned());
            return Some((comp, asid.to_owned()));
        }
        if let Some((comp, asid)) = &self.last_session_focus {
            if self.session_on_computer(comp, asid).is_some()
                || self
                    .tiles
                    .iter()
                    .any(|t| t.asid.as_deref() == Some(asid.as_str()))
            {
                return Some((comp.clone(), asid.clone()));
            }
        }
        None
    }

    pub fn is_git_window_open_for(&self, target_asid: Option<&str>) -> bool {
        let resolved_session = match target_asid {
            Some(asid) => {
                let comp = self
                    .computer_of_session(asid)
                    .unwrap_or_else(|| self.current_computer().to_owned());
                Some((comp, asid.to_owned()))
            }
            None => self.active_git_session(),
        };
        if let Some((comp, asid)) = resolved_session {
            if let Some(info) = self
                .session_on_computer(&comp, &asid)
                .or_else(|| self.session_by_id(&asid))
            {
                if let Some(git) = self.session_git(&comp, info) {
                    let remote = Self::is_remote_computer_id(&comp).then_some(comp);
                    if let Some(root) = git.repo_root.as_deref() {
                        if self
                            .find_lazygit_tile(remote.as_deref(), std::path::Path::new(root))
                            .is_some()
                        {
                            return true;
                        }
                    }
                }
            }
        }
        self.tile_of_plugin("git").is_some()
    }

    /// Resolve `((computer, asid), remote_computer, repo_root)` for `target_asid`
    /// (or the active agent session / Home folder) when it points inside a Git repository.
    #[allow(clippy::type_complexity)]
    fn resolve_git_window_target(
        &self,
        target_asid: Option<&str>,
    ) -> Option<(Option<(String, String)>, Option<String>, PathBuf)> {
        let target_session = match target_asid {
            Some(asid) => {
                let comp = self
                    .tiles
                    .get(self.focus)
                    .filter(|t| t.asid.as_deref() == Some(asid))
                    .and_then(|t| t.computer.clone())
                    .or_else(|| self.computer_of_session(asid))
                    .unwrap_or_else(|| self.current_computer().to_owned());
                Some((comp, asid.to_owned()))
            }
            None => self.active_git_session(),
        };
        if let Some((comp, asid)) = target_session {
            let info = self
                .session_on_computer(&comp, &asid)
                .or_else(|| self.session_by_id(&asid))?;
            let git = self.session_git(&comp, info)?;
            let remote = Self::is_remote_computer_id(&comp).then_some(comp.clone());
            let root = git.repo_root.or_else(|| info.directory.clone())?;
            return Some((Some((comp, asid)), remote, PathBuf::from(root)));
        }
        let cwd = self.start_cwd.text.trim();
        let candidate = if cwd.is_empty() {
            self.terminal_cwd()
        } else {
            PathBuf::from(cwd)
        };
        let comp = self.current_computer().to_owned();
        if Self::is_remote_computer_id(&comp) {
            self.branches
                .get(&candidate.display().to_string())
                .filter(|b| b.current.is_some())
                .map(|_| (None, Some(comp), candidate))
        } else {
            muqun_gateway::agents::domain::session::inspect_session_git_info(
                &candidate.to_string_lossy(),
            )
            .map(|g| {
                let root = g
                    .repo_root
                    .map(PathBuf::from)
                    .unwrap_or_else(|| candidate.clone());
                (None, None, root)
            })
        }
    }

    /// Open (or toggle/focus) a unified floating Git window (`popped = true`
    /// with `•••  ✕` header controls). Launches `lazygit` inside the floating
    /// window when installed on the target host; falls back to the built-in Git
    /// Workbench floating window when `lazygit` is not installed.
    pub fn open_git_window_for(&mut self, target_asid: Option<&str>) {
        let _ = self.open_git_window_for_inner(target_asid);
    }

    fn open_git_window_for_inner(&mut self, target_asid: Option<&str>) -> bool {
        if !crate::plugin::is_enabled("git", &self.cfg.plugins_disabled) {
            return false;
        }
        let Some((origin_session, remote_computer, repo_cwd)) =
            self.resolve_git_window_target(target_asid)
        else {
            return false;
        };

        // 1. Toggle or focus an already-open `lazygit` floating window for this repo.
        if let Some((tile_idx, tab_idx)) =
            self.find_lazygit_tile(remote_computer.as_deref(), &repo_cwd)
        {
            if self.mode == Mode::Session && self.focus == tile_idx {
                self.term_close_tab(tab_idx);
            } else {
                if let Some(origin) = origin_session {
                    self.last_session_focus = Some(origin.clone());
                    self.git_return_session = Some(origin);
                }
                self.release_plugin_page();
                self.mode = Mode::Session;
                if !self.tiles.get(tile_idx).is_some_and(|t| t.popped) {
                    self.toggle_tile_pop_at(tile_idx);
                }
                self.focus_tile(tile_idx);
                self.focus_terminal();
            }
            return true;
        }

        // 2. Check whether `lazygit` is installed on the target host.
        let lazygit_cmd = match remote_computer.as_deref() {
            None => muqun_gateway::agents::tasks::find_on_path("lazygit")
                .map(|exe| format!("exec {}\n", terminal_panel::shell_quote_path(&exe))),
            Some(comp) => {
                let known_installed = comp == self.current_computer()
                    && self
                        .agent_settings
                        .loaded
                        .as_ref()
                        .and_then(|s| s.has_lazygit)
                        == Some(true);
                known_installed.then(|| "exec lazygit\n".to_owned())
            }
        };

        if let Some(cmd) = lazygit_cmd {
            self.git_lazygit_unavailable_on = None;
            self.close_other_popped_lazygit_windows(remote_computer.as_deref(), &repo_cwd);
            if let Some(origin) = origin_session {
                self.last_session_focus = Some(origin.clone());
                self.git_return_session = Some(origin);
            }
            self.open_lazygit_floating_tile(remote_computer, repo_cwd, cmd);
            return true;
        }

        self.git_lazygit_unavailable_on = Some(
            remote_computer
                .clone()
                .unwrap_or_else(|| self.current_computer().to_owned()),
        );
        // 3. Fallback when `lazygit` is not installed: toggle or open the
        //    built-in Git Workbench as a unified floating window (`•••  ✕`).
        if let Some(i) = self.tile_of_plugin("git") {
            if self.mode == Mode::Session
                && self.focus == i
                && self.tiles[i].popped
                && origin_session
                    .as_ref()
                    .is_none_or(|(_, asid)| self.panel_target_asid() == Some(asid.as_str()))
            {
                self.close_tile(i);
                return true;
            }
        }
        if let Some((comp, asid)) = origin_session {
            self.last_session_focus = Some((comp.clone(), asid.clone()));
            self.git_return_session = Some((comp, asid.clone()));
            if matches!(self.panel_target, PanelTarget::Pinned(_)) {
                self.panel_target = PanelTarget::Pinned(asid.clone());
            }
            self.refresh_git_panel_for(&asid, false);
        }
        self.open_plugin_float("git");
        if let Some(i) = self.tile_of_plugin("git") {
            self.tiles[i].floating_rect = Some(Self::git_floating_rect(i, self.tile_grid));
            self.persist_tiles();
        }
        true
    }

    fn open_lazygit_floating_tile(
        &mut self,
        remote_computer: Option<String>,
        repo_cwd: PathBuf,
        command: String,
    ) {
        self.release_plugin_page();
        // Ensure a background tile exists so the new `lazygit` tile pops over it.
        if !self.in_split() {
            let current = self.selected.clone();
            let current_comp = current.as_ref().map(|_| self.active_session_computer());
            if self.tiles.is_empty() {
                self.tiles.push(Tile {
                    content: match &current {
                        Some(asid) => TileContent::Session(asid.clone()),
                        None => TileContent::Empty,
                    },
                    asid: current,
                    computer: current_comp,
                    ..Tile::default()
                });
            } else if let (Some(asid), Some(comp)) = (current, current_comp) {
                self.tiles[0].set_session_on(comp, asid);
            }
            self.focus = 0;
            self.tile_tree = crate::config::TileNode::Leaf(0);
        }

        let at = if self.tiles.len() == 1 && self.tiles[0].is_empty() && self.selected.is_none() {
            self.add_tile()
        } else {
            match self.tiles.iter().position(|t| t.is_empty()) {
                Some(empty) => empty,
                None if self.tiles.len() < MAX_TILES => self.add_tile(),
                None => {
                    self.toast(
                        "Workspace is full",
                        Some("Close a pane before opening lazygit.".into()),
                    );
                    return;
                }
            }
        };

        // Preserve any existing terminal tile's bound tab before creating the dedicated lazygit tab.
        let prev_term_bindings: Vec<(usize, Option<usize>)> = self
            .tiles
            .iter()
            .enumerate()
            .filter(|(idx, t)| *idx != at && t.is_terminal())
            .map(|(idx, t)| (idx, t.term_tab.or(Some(self.term.active_tab))))
            .collect();

        self.ensure_term_tabs_seeded(false);
        if let Some(cur) = self.term.tabs.get_mut(self.term.active_tab) {
            cur.session = self.term.session.clone();
            cur.frame = self.term.frame.clone();
        }
        let tab_id = self.term.next_tab_id;
        self.term.next_tab_id += 1;
        if let Some(ref comp) = remote_computer {
            self.term.remote_tabs.insert(tab_id, comp.clone());
        }
        self.term
            .lazygit_tabs
            .insert(tab_id, (remote_computer.clone(), repo_cwd.clone()));
        self.term.tabs.push(terminal_panel::TermTab {
            id: tab_id,
            session: None,
            frame: None,
            cwd: repo_cwd.clone(),
            title: Some("lazygit".into()),
            pending_command: Some(command),
        });
        let lazygit_tab_idx = self.term.tabs.len() - 1;
        self.term.active_tab = lazygit_tab_idx;
        self.term.session = None;
        self.term.frame = None;

        for (idx, bound) in prev_term_bindings {
            if let Some(t) = self.tiles.get_mut(idx) {
                t.term_tab = bound;
            }
        }

        self.tiles[at].set_terminal_tab(lazygit_tab_idx);
        self.tiles[at].popped = true;
        self.tiles[at].floating_rect = Some(Self::git_floating_rect(at, self.tile_grid));
        self.mode = Mode::Session;
        self.focus_tile(at);
        self.focus_terminal();
        self.start_terminal_on(remote_computer, repo_cwd);
        self.persist_tiles();
    }

    pub fn open_activity_panel(&mut self) {
        if !crate::plugin::is_enabled("activity", &self.cfg.plugins_disabled) {
            return;
        }
        if self.selected.is_some() {
            if self.mode != Mode::Session {
                self.go(Mode::Session);
            }
            if self.tiles.is_empty() {
                self.tiles.push(Tile::default());
                self.focus = 0;
            }
            self.set_tile_inline_panel(self.focus, Some(TileInlinePanel::Activity));
        } else {
            self.open_plugin_drawer("activity");
        }
    }

    pub fn toggle_activity_panel(&mut self) {
        if !crate::plugin::is_enabled("activity", &self.cfg.plugins_disabled) {
            return;
        }
        if self.selected.is_some() {
            if self.mode != Mode::Session {
                self.go(Mode::Session);
            }
            if self.tiles.is_empty() {
                self.tiles.push(Tile::default());
                self.focus = 0;
            }
            self.toggle_tile_inline_panel(self.focus, TileInlinePanel::Activity);
        } else if self.right_open
            && self.active_plugin_drawer.as_deref() == Some("activity")
            && !self.term.open
        {
            self.close_plugin_drawer();
        } else {
            self.open_plugin_drawer("activity");
        }
    }

    fn request_session_catalog(&mut self, info: &AgentSessionInfo) {
        let request = self.next_token;
        if self.selected.as_deref() == Some(&info.asid.0) {
            self.catalog_request = request;
        } else if let Some(tile) = self
            .tiles
            .iter_mut()
            .find(|t| t.asid.as_deref() == Some(&info.asid.0))
        {
            tile.slot.catalog_request = request;
        } else {
            return;
        }
        self.next_token += 1;
        if let Some(comp) = self.computer_of_session(&info.asid.0) {
            self.sync_session_computer(&comp, &info.asid.0);
        }
        self.send(Command::Compose(
            crate::model::compose::ComposeCommand::Catalog {
                request,
                agent: info.agent_id.clone(),
                directory: info.directory.clone(),
                asid: Some(info.asid.clone()),
            },
        ));
    }

    /// The composer's catalogue, branch and bypass state for a freshly opened session.
    pub(super) fn session_opened(&mut self, info: &AgentSessionInfo) {
        if self
            .pending_start
            .as_ref()
            .is_some_and(|(pending, _)| pending == &info.asid.0)
        {
            return;
        }
        use crate::model::compose::ComposeCommand as C;
        self.request_session_catalog(info);
        if !self.is_remote_session() {
            if let Some(cwd) = info.directory.clone() {
                self.send(Command::Compose(C::Branch { cwd }));
            }
        }
        self.send(Command::Compose(C::ListPeers));
        if self.right_open {
            self.refresh_active_right_panel();
        }
    }

    // ---- split tiles ---------------------------------------------------------------

    /// Render the tile workspace, including a standalone plugin or terminal window.
    pub fn in_split(&self) -> bool {
        self.tiles.len() >= 2
            || self.tiles.iter().any(|tile| tile.dock_key.is_some())
            || self.tiles.first().is_some_and(|tile| {
                matches!(
                    tile.content,
                    TileContent::Custom { .. } | TileContent::Terminal
                )
            })
    }

    /// Multiple tiles are simultaneously visible (not zoomed to a single tile),
    /// so message content and composers use 100% tile width with horizontal padding
    /// instead of centering at `FEED_MAX_W`.
    pub fn has_multiple_visible_tiles(&self) -> bool {
        self.tiles.len() >= 2 && self.zoomed_tile.is_none()
    }

    pub fn tile_of(&self, asid: &str) -> Option<usize> {
        self.tiles
            .iter()
            .position(|t| t.asid.as_deref() == Some(asid))
    }

    /// The terminal tile showing the live (active) shell: the focused terminal
    /// tile, else the one bound to the active tab, else the first terminal tile.
    /// Exactly one terminal tile is live, so only it carries the keyboard sink.
    pub fn tile_of_terminal(&self) -> Option<usize> {
        if self.tiles.get(self.focus).is_some_and(Tile::is_terminal) {
            return Some(self.focus);
        }
        let active = self.term.active_tab;
        self.tiles
            .iter()
            .position(|t| t.is_terminal() && t.term_tab.is_none_or(|tab| tab == active))
            .or_else(|| self.tiles.iter().position(Tile::is_terminal))
    }

    /// The terminal tab a non-live terminal tile shows, when it is bound to one.
    pub fn tile_terminal_tab(&self, i: usize) -> Option<usize> {
        let tile = self.tiles.get(i).filter(|t| t.is_terminal())?;
        if self.tile_of_terminal() == Some(i) {
            return Some(self.term.active_tab);
        }
        tile.term_tab.filter(|tab| *tab < self.term.tabs.len())
    }

    pub fn has_terminal_tile(&self) -> bool {
        self.tiles.iter().any(|t| t.is_terminal())
    }

    /// Move the focused session's view state out of the top-level fields.
    fn take_slot(&mut self) -> SessionSlot {
        SessionSlot {
            draft: std::mem::replace(&mut self.draft, TextEdit::new("").rich()),
            queue: std::mem::take(&mut self.queue),
            staged: std::mem::take(&mut self.staged),
            diff_stat: std::mem::take(&mut self.diff_stat),
            diff: self.diff.take(),
            show_diff: std::mem::replace(&mut self.show_diff, false),
            diff_active_file: std::mem::take(&mut self.diff_active_file),
            revert_staged: std::mem::replace(&mut self.revert_staged, false),
            catalog: self.catalog.take(),
            catalog_request: std::mem::take(&mut self.catalog_request),
            descendants: std::mem::take(&mut self.descendants),
            saved_permissions: std::mem::take(&mut self.saved_permissions),
        }
    }

    fn put_slot(&mut self, slot: SessionSlot) {
        self.draft = slot.draft;
        self.queue = slot.queue;
        self.staged = slot.staged;
        self.diff_stat = slot.diff_stat;
        self.diff = slot.diff;
        self.show_diff = slot.show_diff;
        self.diff_active_file = slot.diff_active_file;
        self.revert_staged = slot.revert_staged;
        self.catalog = slot.catalog;
        self.catalog_request = slot.catalog_request;
        self.descendants = slot.descendants;
        self.saved_permissions = slot.saved_permissions;
    }

    /// Route native keyboard focus after activating a split pane.
    pub(super) fn focus_pane_input(&mut self, tx: &mut rune::Tx) {
        fx::trigger_kinetic_wake();
        match self.tiles.get(self.focus).map(|tile| &tile.content) {
            Some(TileContent::Session(_)) if !self.timeline_search.active => {
                tx.focus("draft", false)
            }
            Some(TileContent::Terminal) => self.focus_terminal_tx(tx),
            _ => {}
        }
    }

    /// Pin the Shepherd window to tile `i`'s session on explicit click/open.
    pub fn pin_tile_session(&mut self, i: usize) {
        if let Some(TileContent::Session(asid)) = self.tiles.get(i).map(|tile| &tile.content) {
            self.orchestration.pinned_session = Some(asid.clone());
        }
    }

    /// Focus tile `i` from pointer hover so hover-paste works without switching
    /// the session pinned in the Shepherd orchestration window.
    pub fn focus_tile_from_hover(&mut self, i: usize) {
        let keep = self
            .orchestration
            .pinned_session
            .clone()
            .or_else(|| self.selected.clone());
        self.focus_tile(i);
        if keep.is_some() {
            self.orchestration.pinned_session = keep;
        }
    }

    /// Give tile `i` the keyboard: its session or window becomes active,
    /// and the old focused tile keeps its state in its slot.
    pub fn focus_tile(&mut self, i: usize) {
        fx::trigger_kinetic_wake();
        self.pin_tile_session(i);
        self.dock_focused = self
            .tiles
            .get(i)
            .is_some_and(|tile| tile.dock_key.is_some());
        if i >= self.tiles.len() {
            self.mode = Mode::Session;
            composer::restore_attachments(self);
            return;
        }
        if let Some(id) = self.tiles[i].dock_key.clone() {
            if self.selected_dock_tab() != Some(id.as_str()) {
                self.open_plugin_drawer(&id);
                return;
            }
        }
        if i == self.focus {
            self.mode = Mode::Session;
            let current_content = self.tiles[i].content.clone();
            match &current_content {
                TileContent::Session(asid) => {
                    self.last_session_focus = Some((self.tile_computer(i), asid.clone()));
                    if self.selected.as_ref() != Some(asid) {
                        self.selected = Some(asid.clone());
                        self.sync_watch();
                        if self.catalog.is_none() {
                            if let Some(info) = self.current().cloned() {
                                self.session_opened(&info);
                            }
                        }
                    }
                    self.draft.focused = true;
                    self.term.sink.focused = false;
                }
                TileContent::Terminal => {
                    self.term.sink.focused = true;
                    self.draft.focused = false;
                    self.sync_tile_terminal_tab(i);
                }
                _ => {}
            }
            composer::restore_attachments(self);
            return;
        }
        let old = self.take_slot();
        self.pending_staged_send = None;
        self.tiles[self.focus].slot = old;
        let new = std::mem::take(&mut self.tiles[i].slot);
        self.put_slot(new);
        self.focus = i;
        self.selected = self.tiles[i].asid.clone();
        if self.timeline_search.active {
            if let Some(asid) = self.selected.clone() {
                self.update_timeline_search_matches(&asid);
            } else {
                self.close_timeline_search();
            }
        }
        self.menu = None;
        self.context_open = None;
        self.reset_panel_session_state(false);
        self.mode = Mode::Session;

        let next_content = self.tiles[i].content.clone();
        match &next_content {
            TileContent::Session(asid) => {
                self.last_session_focus = Some((self.tile_computer(i), asid.clone()));
                self.draft.focused = true;
                self.term.sink.focused = false;
                self.sync_watch();
                if self.catalog.is_none() {
                    if let Some(info) = self.current().cloned() {
                        self.session_opened(&info);
                    }
                } else if self.right_open {
                    self.refresh_active_right_panel();
                }
            }
            TileContent::Terminal => {
                self.term.sink.focused = true;
                self.draft.focused = false;
                if self.term.session.is_none()
                    && self.term.tabs.is_empty()
                    && !self.should_defer_terminal_spawn()
                {
                    self.start_terminal();
                }
                self.sync_tile_terminal_tab(i);
            }
            TileContent::Empty => {
                self.draft.focused = false;
                self.term.sink.focused = false;
            }
            _ => {}
        }
        composer::restore_attachments(self);
        self.sync_tray();
    }

    /// Ensure `s.term.active_tab` matches the terminal tab bound to tile `i`.
    pub(crate) fn sync_tile_terminal_tab(&mut self, i: usize) {
        let Some(tile) = self.tiles.get(i) else {
            return;
        };
        if !tile.is_terminal() {
            return;
        }
        if let Some(tab_idx) = tile.term_tab {
            if tab_idx < self.term.tabs.len() {
                if self.term.active_tab != tab_idx {
                    if let Some(cur) = self.term.tabs.get_mut(self.term.active_tab) {
                        cur.session = self.term.session.clone();
                        cur.frame = self.term.frame.clone();
                    }
                    self.term.active_tab = tab_idx;
                    self.term.session = self.term.tabs[tab_idx].session.clone();
                    self.term.frame = self.term.tabs[tab_idx].frame.clone();
                    if let Some(sz) = self
                        .term
                        .tab_sizes
                        .get(&self.term.tabs[tab_idx].id)
                        .copied()
                        .or_else(|| self.measured_terminal_size())
                    {
                        self.term.size = Some(sz);
                    }
                }
                return;
            }
        }
        self.tiles[i].term_tab = Some(self.term.active_tab);
    }

    /// Tell the core which sessions are on screen in split tiles, and who is focused.
    fn sync_watch(&self) {
        let mut watched: Vec<AgentSessionId> = Vec::new();
        for (i, t) in self.tiles.iter().enumerate() {
            let Some(asid) = t.asid.as_deref() else {
                continue;
            };
            if asid.starts_with("new-") {
                continue;
            }
            let comp = self.tile_computer(i);
            self.sync_session_computer(&comp, asid);
            let id = AgentSessionId(asid.to_owned());
            if !watched.contains(&id) {
                watched.push(id);
            }
        }
        for asid in self.orchestration.tracked_asids() {
            if !watched.contains(&asid) {
                watched.push(asid);
            }
        }
        self.send(Command::WatchSessions(watched));
        if let Some(ref asid) = self.selected {
            if !asid.starts_with("new-") {
                let active_comp = self.active_session_computer();
                self.sync_session_computer(&active_comp, asid);
                self.send(Command::FocusSession(AgentSessionId(asid.clone())));
            }
        }
    }

    /// Open `asid` beside the current session(s): it fills an empty pane,
    /// or splits the focused pane (Hyprland's dwindle), or at the most
    /// panes takes the focused pane's place. The pane it lands in takes
    /// focus; a session already in a pane just takes focus.
    pub fn open_in_tile(&mut self, asid: &str) {
        let computer = self
            .computer_of_session(asid)
            .unwrap_or_else(|| self.current_computer().to_string());
        self.open_in_tile_on(&computer, asid);
    }

    pub fn open_in_tile_on(&mut self, computer: &str, asid: &str) {
        let computer = crate::config::normalize_active_computer(computer);
        if self.computer_needs_pairing(&computer) {
            self.open_pairing(computer);
            return;
        }
        self.session_open_errors.remove(asid);
        crate::platform::notify::withdraw(&crate::model::fleet_attention::notice_key(
            &computer, asid,
        ));
        self.bump_sidebar_opened(&computer, asid);
        self.release_plugin_page();
        if let Some(i) = self.tile_of_on(&computer, asid) {
            self.focus_tile(i);
            return;
        }
        if !self.in_split() {
            let Some(current) = self.selected.clone() else {
                // Nothing open yet to split beside: open as primary session.
                self.open_session_on(&computer, asid);
                return;
            };
            let current_comp = self.active_session_computer();
            if current == asid && current_comp == computer {
                self.mode = Mode::Session;
                return;
            }
            if self.tiles.is_empty() {
                self.tiles.push(Tile::session_on(&current_comp, current));
            } else {
                self.tiles[0].set_session_on(&current_comp, current);
            }
            self.focus = 0;
            self.tile_tree = crate::config::TileNode::Leaf(0);
        }
        if !self.has_open_session_on_other_computer(asid, &computer) {
            self.session_computers
                .insert(asid.to_string(), computer.clone());
        }
        self.right_open = false;
        self.right.set_open(false);
        let at = match self.tiles.iter().position(|t| t.is_empty()) {
            Some(empty) => empty,
            None if self.tiles.len() < MAX_TILES => self.add_tile(),
            None => {
                self.open_here_on(&computer, asid);
                return;
            }
        };
        self.track_shared_draft(&computer, asid);
        self.tiles[at].set_session_on(&computer, asid);
        self.tiles[at].slot = SessionSlot {
            draft: TextEdit::new(
                self.cfg
                    .general
                    .shared_drafts
                    .get(&self.session_draft_key_on(&computer, asid))
                    .map(|memory| memory.text().to_owned())
                    .or_else(|| {
                        self.cfg
                            .general
                            .drafts
                            .get(&self.session_draft_key_on(&computer, asid))
                            .cloned()
                    })
                    .unwrap_or_default(),
            )
            .rich(),
            ..SessionSlot::default()
        };
        self.mode = Mode::Session;
        let is_optimistic = asid.starts_with("new-")
            || self
                .pending_start
                .as_ref()
                .is_some_and(|(pending, _)| pending == asid);
        if !is_optimistic {
            self.send_open_tile(Some(&computer), asid);
        }
        self.focus_tile(at);
        self.sync_watch();
        self.persist_tiles();
    }

    /// Open the terminal in a split tile beside the current view.
    /// If a terminal tile is already focused, splits a new independent terminal tile beside it.
    pub fn open_terminal_tile(&mut self) {
        if let Some(i) = self.tile_of_terminal() {
            if self.in_split() && self.focus == i {
                self.split_terminal_tile();
            } else {
                self.focus_tile(i);
            }
            return;
        }
        if self.term.open {
            self.close_terminal();
        } else {
            self.remove_dock_tab("terminal", false);
        }

        if !self.in_split() {
            let current = self.selected.clone();
            let current_comp = current.as_ref().map(|_| self.active_session_computer());
            if self.tiles.is_empty() {
                self.tiles.push(Tile {
                    content: match &current {
                        Some(asid) => TileContent::Session(asid.clone()),
                        None => TileContent::Empty,
                    },
                    asid: current,
                    computer: current_comp,
                    ..Tile::default()
                });
            } else if let (Some(asid), Some(comp)) = (current, current_comp) {
                self.tiles[0].set_session_on(comp, asid);
            }
            self.focus = 0;
            self.tile_tree = crate::config::TileNode::Leaf(0);
        }

        let at = match self.tiles.iter().position(|t| t.is_empty()) {
            Some(empty) => empty,
            None if self.tiles.len() < MAX_TILES => self.add_tile(),
            None => self.focus,
        };

        self.tiles[at].set_terminal_tab(self.term.active_tab);
        self.mode = Mode::Session;
        self.focus_tile(at);
        if self.term.session.is_none()
            && self.term.tabs.is_empty()
            && !self.should_defer_terminal_spawn()
        {
            self.start_terminal();
        }
        self.persist_tiles();
    }

    /// Split a new independent terminal tile beside the currently focused tile,
    /// assigning it an unused terminal tab or spawning a new terminal tab for it.
    pub fn split_terminal_tile(&mut self) {
        if !self.has_terminal_tile() {
            self.open_terminal_tile();
            return;
        }
        self.close_terminal();
        self.right_open = false;
        self.right.set_open(false);

        let at = match self.tiles.iter().position(|t| t.is_empty()) {
            Some(empty) => empty,
            None if self.tiles.len() < MAX_TILES => self.add_tile(),
            None => return,
        };
        tiles::fill_terminal_tile(self, at);
    }

    /// An empty tile splitting the focused one; its index.
    fn add_tile(&mut self) -> usize {
        let mut tree = self.tile_layout();
        let new = self.tiles.len();
        dwindle::insert(&mut tree, self.focus, new, self.tile_grid);
        self.tile_tree = tree;
        let mut tile = Tile::empty();
        if self.cfg.ui.tile_mode == crate::config::TileLayoutMode::Floating {
            tile.floating_rect = Some(Self::default_floating_rect(new, self.tile_grid));
        }
        self.tiles.push(tile);
        new
    }

    /// Default cascaded floating window rect for tile `i` within `stage`.
    pub fn default_floating_rect(i: usize, stage: [f32; 2]) -> [f32; 4] {
        Self::default_floating_rect_for_tile(None, i, stage)
    }

    /// Default floating window rect tailored to `tile` (e.g. compact portrait size for `simfarm`).
    pub fn default_floating_rect_for_tile(
        tile: Option<&Tile>,
        i: usize,
        stage: [f32; 2],
    ) -> [f32; 4] {
        let sw = if stage[0] > 100.0 { stage[0] } else { 1120.0 };
        let sh = if stage[1] > 100.0 { stage[1] } else { 760.0 };
        let step = (i % 6) as f32 * 32.0;
        let is_portrait_simulator = matches!(
            tile.map(|t| &t.content),
            Some(TileContent::Custom { kind, .. }) if kind == "simfarm"
        );
        if is_portrait_simulator {
            let w = 436.0_f32.min((sw - 48.0).max(340.0));
            let h = (sh * 0.84).clamp(420.0, 820.0_f32.min((sh - 40.0).max(420.0)));
            let x = (sw - w - 28.0 - step).max(16.0);
            let y = (24.0 + step).min((sh - h - 16.0).max(16.0));
            return [x, y, w, h];
        }
        let w = (sw * 0.56).clamp(420.0, (sw - 48.0).max(420.0));
        let h = (sh * 0.68).clamp(320.0, (sh - 48.0).max(320.0));
        let x = (36.0 + step).min((sw - w - 16.0).max(16.0));
        let y = (28.0 + step).min((sh - h - 16.0).max(16.0));
        [x, y, w, h]
    }

    /// Active tile layout mode (`Dwindle`, `Scrolling`, or `Floating`).
    pub fn tile_layout_mode(&self) -> crate::config::TileLayoutMode {
        self.cfg.ui.tile_mode
    }

    /// Switch the workspace tile layout mode (`Dwindle`, `Scrolling`, `Floating`).
    pub fn set_tile_layout_mode(&mut self, mode: crate::config::TileLayoutMode) {
        self.zoomed_tile = None;
        if mode == crate::config::TileLayoutMode::Floating {
            let grid = self.tile_grid;
            for (i, t) in self.tiles.iter_mut().enumerate() {
                if t.floating_rect.is_none() {
                    let rect = Self::default_floating_rect_for_tile(Some(t), i, grid);
                    t.floating_rect = Some(rect);
                }
            }
        }
        self.edit(ConfigEdit::TileMode(mode));
        let language = self.cfg.general.language;
        let msg = format!(
            "{}: {}",
            copy::tr(language, "Layout"),
            copy::tr(language, mode.label())
        );
        self.toast(msg, None);
    }

    /// Cycle through Omarchy 4.5 workspace layout modes (`Dwindle` → `Scrolling` → `Floating`).
    pub fn cycle_tile_layout(&mut self) {
        let next = self.cfg.ui.tile_mode.next();
        self.set_tile_layout_mode(next);
    }

    /// Cycle backward through workspace layout modes.
    pub fn cycle_tile_layout_prev(&mut self) {
        let prev = self.cfg.ui.tile_mode.prev();
        self.set_tile_layout_mode(prev);
    }

    /// Flip the orientation of the focused tile's parent split (Omarchy `Super+J`).
    pub fn toggle_tile_split_axis(&mut self) {
        if !self.in_split() {
            return;
        }
        let mut tree = self.tile_layout();
        if dwindle::toggle_parent_split(&mut tree, self.focus) {
            self.tile_tree = tree;
            self.persist_tiles();
        }
    }

    /// Reset all split ratios in the tile tree to 50/50.
    pub fn equalize_tiles(&mut self) {
        if !self.in_split() {
            return;
        }
        let mut tree = self.tile_layout();
        dwindle::equalize(&mut tree);
        self.tile_tree = tree;
        self.persist_tiles();
    }

    /// Split the focused tile explicitly side-by-side (`across = true`) or stacked (`across = false`).
    pub fn split_tile_with_axis(&mut self, across: bool) {
        if self.tiles.len() >= MAX_TILES {
            return;
        }
        self.right_open = false;
        self.right.set_open(false);
        self.zoomed_tile = None;
        if !self.in_split() {
            let Some(current) = self.selected.clone() else {
                return;
            };
            let current_comp = self.active_session_computer();
            if self.tiles.is_empty() {
                self.tiles.push(Tile::session_on(current_comp, current));
            } else {
                self.tiles[0].set_session_on(current_comp, current);
            }
            self.focus = 0;
            self.tile_tree = crate::config::TileNode::Leaf(0);
        }
        let mut tree = self.tile_layout();
        let new = self.tiles.len();
        dwindle::insert_with_axis(&mut tree, self.focus, new, across);
        self.tile_tree = tree;
        let mut tile = Tile::empty();
        if self.cfg.ui.tile_mode == crate::config::TileLayoutMode::Floating {
            tile.floating_rect = Some(Self::default_floating_rect(new, self.tile_grid));
        }
        self.tiles.push(tile);
        self.mode = Mode::Session;
        self.focus_tile(new);
    }

    /// Maximize / restore the focused tile (Omarchy `Super+Alt+F`).
    pub fn toggle_tile_zoom(&mut self) {
        self.toggle_tile_zoom_at(self.focus);
    }

    /// Maximize / restore tile `i`.
    pub fn toggle_tile_zoom_at(&mut self, i: usize) {
        if !self.in_split() || i >= self.tiles.len() {
            self.zoomed_tile = None;
            return;
        }
        self.undock_tile(i);
        if self.zoomed_tile == Some(i) {
            self.zoomed_tile = None;
        } else {
            self.focus_tile(i);
            self.zoomed_tile = Some(i);
        }
    }

    /// Pop out / un-pop the focused tile as a pinned floating overlay window (Omarchy `Super+O`).
    pub fn toggle_tile_pop(&mut self) {
        self.toggle_tile_pop_at(self.focus);
    }

    /// Pop out / un-pop tile `i` as a pinned floating overlay window.
    pub fn toggle_tile_pop_at(&mut self, i: usize) {
        if !self.in_split() || i >= self.tiles.len() {
            return;
        }
        self.undock_tile(i);
        let grid = self.tile_grid;
        let next = !self.tiles[i].popped;
        // Ensure at least one tile remains un-popped in the background.
        let unpopped_others = self
            .tiles
            .iter()
            .enumerate()
            .filter(|(idx, t)| *idx != i && !t.popped)
            .count();
        if next && unpopped_others == 0 {
            self.set_tile_layout_mode(crate::config::TileLayoutMode::Floating);
            return;
        }
        self.tiles[i].popped = next;
        if next && self.tiles[i].floating_rect.is_none() {
            let rect = Self::default_floating_rect_for_tile(self.tiles.get(i), i, grid);
            self.tiles[i].floating_rect = Some(rect);
        }
        self.focus_tile(i);
    }

    /// Complete a drag-and-drop of tile `src` onto tile `dst` in `zone`.
    pub fn drop_tile_on(&mut self, src: usize, dst: usize, zone: dwindle::DropZone) {
        if src >= self.tiles.len() || dst >= self.tiles.len() || src == dst {
            return;
        }
        if zone == dwindle::DropZone::Center {
            self.swap_tiles(src, dst);
        } else {
            let tree = self.tile_layout();
            self.tile_tree = dwindle::move_and_split(&tree, src, dst, zone);
            self.focus_tile(src);
            self.persist_tiles();
        }
    }

    /// How the tiles sit: the kept tree, or (when it no longer matches the
    /// tiles) the dwindle spiral of as many.
    pub fn tile_layout(&self) -> crate::config::TileNode {
        let n = self.tiles.len().max(1);
        if self.tile_tree.fits(n) {
            self.tile_tree.clone()
        } else {
            dwindle::build(n, self.tile_grid)
        }
    }

    /// Set the share of the split at `path` (dragging the gap in it).
    pub fn set_tile_ratio(&mut self, path: &[bool], ratio: f32) {
        let mut tree = self.tile_layout();
        if let Some(crate::config::TileNode::Split { ratio: r, .. }) = tree.at_mut(path) {
            *r = ratio.clamp(dwindle::MIN_RATIO, 1.0 - dwindle::MIN_RATIO);
        }
        self.tile_tree = tree;
    }

    /// Add an empty pane splitting the focused one, offering a session to
    /// pick (the Split action), and focus it.
    pub fn split(&mut self) {
        if self.tiles.len() >= MAX_TILES {
            return;
        }
        // The inspector describes one session; tiles need the width.
        self.right_open = false;
        self.right.set_open(false);
        self.zoomed_tile = None;
        if !self.in_split() {
            let Some(current) = self.selected.clone() else {
                return;
            };
            let current_comp = self.active_session_computer();
            if self.tiles.is_empty() {
                self.tiles.push(Tile::session_on(current_comp, current));
            } else {
                self.tiles[0].set_session_on(current_comp, current);
            }
            self.focus = 0;
            self.tile_tree = crate::config::TileNode::Leaf(0);
        }
        let new = self.add_tile();
        self.mode = Mode::Session;
        self.focus_tile(new);
    }

    /// Leave split view: keep the focused pane's session, close the others.
    pub fn unsplit(&mut self) {
        self.zoomed_tile = None;
        self.tile_card_drag = None;
        let mut j = self.tiles.len();
        while j > 0 {
            j -= 1;
            if j != self.focus && self.tiles.len() > 1 {
                self.close_tile(j);
            }
        }
    }

    /// Close tile `i`; one tile left means the pane goes back to one session.
    pub fn close_tile(&mut self, i: usize) {
        if i >= self.tiles.len() {
            return;
        }
        self.undock_tile(i);
        self.tile_card_drag = None;
        if let Some(z) = self.zoomed_tile {
            if z == i {
                self.zoomed_tile = None;
            } else if z > i {
                self.zoomed_tile = Some(z - 1);
            }
        }
        let gone_comp = self.tile_computer(i);
        let was_git_float = self.tiles[i].popped
            && (self.tiles[i].is_terminal()
                || self.tiles[i].is_empty()
                || matches!(&self.tiles[i].content, TileContent::Custom { kind, .. } if kind == "git"));
        if i == self.focus {
            // Return focus to the session that opened a floating Git / lazygit
            // window when closing it; otherwise hand focus to a neighbour.
            let preferred = if was_git_float {
                self.git_return_session.take().and_then(|(comp, asid)| {
                    (0..self.tiles.len()).find(|&j| {
                        j != i
                            && self.tiles[j].asid.as_deref() == Some(asid.as_str())
                            && self.tile_computer(j) == comp
                    })
                })
            } else {
                None
            };
            let next = preferred.unwrap_or_else(|| {
                if i + 1 < self.tiles.len() {
                    i + 1
                } else {
                    i.saturating_sub(1)
                }
            });
            if next != i {
                self.focus_tile(next);
            }
        } else if was_git_float {
            self.git_return_session = None;
        }
        let gone = self.tiles.remove(i);
        self.term.on_tile_closed(i);
        if let TileContent::Custom { id, kind, .. } = &gone.content {
            self.release_plugin_view(kind, id);
        }
        let orphan_lazygit_tab = if gone.is_terminal() {
            gone.term_tab.filter(|&tab_idx| {
                self.term
                    .tabs
                    .get(tab_idx)
                    .is_some_and(|t| self.term.lazygit_tabs.contains_key(&t.id))
                    && !self
                        .tiles
                        .iter()
                        .any(|t| t.is_terminal() && t.term_tab == Some(tab_idx))
            })
        } else {
            None
        };
        self.tile_tree = dwindle::remove(self.tile_layout_of(self.tiles.len() + 1), i)
            .unwrap_or(crate::config::TileNode::Leaf(0));
        if self.focus > i {
            self.focus -= 1;
        }
        if let Some(asid) = gone.asid.as_deref() {
            // Closing a pane/window must never cause its session to vanish from
            // the Recent sessions sidebar: bump its recent-opened timestamp so
            // it stays right at the top for immediate re-entry.
            if let Some(root) = self.sidebar_root(asid).map(str::to_owned) {
                let key = format!("{gone_comp}:{root}");
                self.sidebar_opened.insert(key, now_ms());
            }
            if self.selected.as_deref() != Some(asid)
                && !self.tiles.iter().any(|t| t.asid.as_deref() == Some(asid))
            {
                self.timelines.remove(asid);
            }
        }
        if let Some(asid) = gone.asid {
            let key = self.session_draft_key_on(&gone_comp, &asid);
            let text = gone.slot.draft.text.clone();
            let stored = self.cfg.general.drafts.get(&key).map_or("", String::as_str);
            if stored != text {
                self.edit(ConfigEdit::Draft { key, text });
            }
        }
        if self.tiles.len() <= 1 && !self.tiles.iter().any(|tile| tile.dock_key.is_some()) {
            self.zoomed_tile = None;
            let last_comp = (!self.tiles.is_empty()).then(|| self.tile_computer(0));
            let last_tile = self.tiles.pop();
            self.tiles.clear();
            self.term.clear_tile_surfaces();
            self.tile_tree = crate::config::TileNode::Leaf(0);
            self.focus = 0;
            if let Some(tile) = last_tile {
                if let Some(asid) = tile.asid {
                    let target_comp = last_comp
                        .or(tile.computer)
                        .or_else(|| self.computer_of_session(&asid))
                        .unwrap_or_else(|| self.current_computer().to_string());
                    let carried_tl = (target_comp != self.current_computer())
                        .then(|| self.timelines.remove(&asid))
                        .flatten();
                    let carried_cat = (target_comp != self.current_computer())
                        .then(|| {
                            if self.selected.as_deref() == Some(asid.as_str()) {
                                self.catalog.clone()
                            } else {
                                tile.slot.catalog.clone()
                            }
                        })
                        .flatten();
                    self.open_session_on(&target_comp, &asid);
                    if let Some(tl) = carried_tl {
                        self.timelines.entry(asid).or_insert(tl);
                    }
                    if self.catalog.is_none() {
                        self.catalog = carried_cat;
                    }
                } else if tile.is_terminal() {
                    self.open_terminal();
                } else if let TileContent::Custom { kind, .. } = tile.content {
                    self.plugin_page_origin = None;
                    self.open_plugin_page(&kind);
                } else if self.selected.is_none() {
                    self.mode = Mode::Home;
                }
            } else if self.selected.is_none() {
                self.mode = Mode::Home;
            }
        }
        self.pending_tile = None;
        self.menu = None;
        self.sync_watch();
        self.persist_tiles();
        if let Some(tab_idx) = orphan_lazygit_tab {
            self.term_close_tab(tab_idx);
        }
    }

    /// The kept tree if it tiles `n` panes, else the spiral of `n`.
    fn tile_layout_of(&self, n: usize) -> crate::config::TileNode {
        if self.tile_tree.fits(n) {
            self.tile_tree.clone()
        } else {
            dwindle::build(n, self.tile_grid)
        }
    }

    /// Swap tiles `i` and `j`: their sessions trade places (focus follows
    /// its session).
    pub fn swap_tiles(&mut self, i: usize, j: usize) {
        if i >= self.tiles.len() || j >= self.tiles.len() || i == j {
            return;
        }
        self.tiles.swap(i, j);
        let both_tiled_terminals = self.tiles[i].is_terminal()
            && self.tiles[j].is_terminal()
            && !self.tiles[i].popped
            && !self.tiles[j].popped;
        if !both_tiled_terminals {
            self.term
                .surface_sizes
                .remove(&terminal_panel::TermSurfaceKey::Tile(i));
            self.term
                .surface_sizes
                .remove(&terminal_panel::TermSurfaceKey::Tile(j));
        }
        if self.focus == i {
            self.focus = j;
        } else if self.focus == j {
            self.focus = i;
        }
        if self.zoomed_tile == Some(i) {
            self.zoomed_tile = Some(j);
        } else if self.zoomed_tile == Some(j) {
            self.zoomed_tile = Some(i);
        }
        self.menu = None;
        self.persist_tiles();
    }

    /// Remember the split for the next launch: its sessions and their
    /// tiling, empty panes left out.
    pub fn persist_tiles(&mut self) {
        if self.pending_start.is_some() {
            return;
        }
        let curr = self.current_computer().to_string();
        let asids: Vec<String> = self
            .tiles
            .iter()
            .filter_map(|t| t.to_persist_key(&curr))
            .collect();
        let mut layout = (self.tiles.len() >= 2).then(|| self.tile_layout());
        for (i, t) in self.tiles.iter().enumerate().rev() {
            if t.is_empty() {
                layout = layout.and_then(|l| dwindle::remove(l, i));
            }
        }
        let layout = layout.filter(|l| asids.len() >= 2 && l.fits(asids.len()));
        if asids != self.cfg.ui.tiles || layout != self.cfg.ui.tile_layout {
            self.edit(ConfigEdit::Tiles { asids, layout });
        }
    }

    /// Put the saved split back once the listed sessions include it.
    fn restore_tiles(&mut self) {
        if self.tiles_restored {
            return;
        }
        if self.cfg.ui.tiles.len() < 2 {
            self.tiles_restored = true;
            return;
        }
        let curr = self.current_computer().to_string();
        let saved: Vec<String> = self
            .cfg
            .ui
            .tiles
            .iter()
            .filter(|key| {
                if key.as_str() == "terminal"
                    || key.starts_with("diff:")
                    || key.starts_with("custom:")
                {
                    true
                } else if let Some((Some(comp), asid)) = parse_persisted_session_key(key) {
                    self.session_on_computer(comp, asid).is_some()
                } else if let Some((None, asid)) = parse_persisted_session_key(key) {
                    self.session_on_computer(&curr, asid).is_some()
                } else {
                    false
                }
            })
            .cloned()
            .collect();
        // Lists arrive agent by agent: wait for every saved tile, or for
        // every agent, before restoring fewer than were saved.
        let all_listed = !self.agents.is_empty()
            && self
                .agents
                .iter()
                .filter(|a| {
                    a.enabled && {
                        use muqun_gateway::platform::discovery::AgentAvailability as A;
                        matches!(a.status, A::Connected | A::Reachable | A::Unknown)
                    }
                })
                .all(|a| self.listed_agents.contains(&a.id));
        if saved.len() < 2 || (saved.len() < self.cfg.ui.tiles.len() && !all_listed) {
            return;
        }
        self.tiles_restored = true;
        self.tiles.clear();
        let mut term_idx = 0usize;
        for key in &saved {
            if let Some((comp_opt, asid)) = parse_persisted_session_key(key) {
                let comp = comp_opt.unwrap_or(&curr);
                self.tiles.push(Tile::session_on(comp, asid));
                continue;
            }
            match TileContent::from_persist_key(key) {
                TileContent::Terminal => {
                    let mut tile = Tile::terminal();
                    tile.term_tab = Some(term_idx);
                    term_idx += 1;
                    self.tiles.push(tile);
                }
                TileContent::Session(asid) => self.tiles.push(Tile::session_on(&curr, asid)),
                TileContent::Diff(path) => self.tiles.push(Tile {
                    content: TileContent::Diff(path),
                    ..Tile::default()
                }),
                TileContent::Custom { id, kind, title } => self.tiles.push(Tile {
                    content: TileContent::Custom { id, kind, title },
                    ..Tile::default()
                }),
                TileContent::Empty => self.tiles.push(Tile::empty()),
            }
        }
        // Opening a restored session persists the current split. Install the
        // saved tree first, otherwise that write replaces it with a fresh spiral.
        let mut layout = self.cfg.ui.tile_layout.clone();
        for (index, key) in self.cfg.ui.tiles.iter().enumerate().rev() {
            if !saved.contains(key) {
                layout = layout.and_then(|tree| dwindle::remove(tree, index));
            }
        }
        self.tile_tree = layout
            .filter(|tree| tree.fits(self.tiles.len()))
            .unwrap_or_else(|| dwindle::build(self.tiles.len(), self.tile_grid));
        self.focus = 0;
        let session_tiles: Vec<(String, String)> = self
            .tiles
            .iter()
            .enumerate()
            .filter_map(|(i, tile)| tile.asid.clone().map(|asid| (self.tile_computer(i), asid)))
            .collect();
        if let Some((first_comp, first_asid)) = session_tiles.first().cloned() {
            self.open_here_on(&first_comp, &first_asid);
            // Watching only subscribes to future events. Every restored pane
            // needs its initial snapshot, including panes nobody has clicked.
            for (comp, asid) in session_tiles {
                if let Some(root) = self.sidebar_root(&asid).map(str::to_owned) {
                    let key = format!("{comp}:{root}");
                    self.sidebar_opened.insert(key, now_ms());
                }
                if !(asid == first_asid && comp == first_comp) && !asid.starts_with("new-") {
                    self.send_open_tile(Some(&comp), &asid);
                }
            }
        }
        self.focus_tile(0);
        self.sync_watch();
        self.persist_tiles();
    }

    /// The slot of `asid`'s tile when it is open but not focused.
    fn parked_slot(&mut self, asid: &str) -> Option<&mut SessionSlot> {
        let i = self.tile_of(asid)?;
        (i != self.focus || self.selected.as_deref() != Some(asid)).then(|| &mut self.tiles[i].slot)
    }

    fn parked_slot_on(&mut self, computer: &str, asid: &str) -> Option<&mut SessionSlot> {
        let i = self.tile_of_on(computer, asid)?;
        let is_focused = i == self.focus
            && self.selected.as_deref() == Some(asid)
            && self.active_session_computer() == crate::config::normalize_active_computer(computer);
        (!is_focused).then(|| &mut self.tiles[i].slot)
    }

    // ---- core → UI ---------------------------------------------------------------

    pub fn apply_updates(&mut self, updates: Vec<Update>) {
        for update in updates {
            match update {
                Update::Computer {
                    computer,
                    generation,
                    updates,
                } => {
                    if self.forgotten_computers.contains(&computer) {
                        continue;
                    }
                    let latest = self
                        .computer_generations
                        .entry(computer.clone())
                        .or_default();
                    let stale = generation < *latest;
                    *latest = (*latest).max(generation);
                    let active = self.current_computer() == computer;
                    for update in updates {
                        let receipt = matches!(&update, Update::SessionCreated(..))
                            || matches!(
                                &update,
                                Update::Composer(composer)
                                    if matches!(
                                        **composer,
                                        ComposerUpdate::Submitted { .. }
                                            | ComposerUpdate::HandedOff { .. }
                                    )
                            );
                        if receipt {
                            if active {
                                self.apply_updates(vec![update]);
                            } else {
                                self.apply_background_receipt(&computer, update);
                            }
                            continue;
                        }
                        if stale {
                            continue;
                        }
                        if active {
                            self.apply_updates(vec![update]);
                        } else {
                            self.apply_background_computer_update(&computer, update);
                        }
                    }
                }
                Update::SessionOpenFailed { asid, message } => {
                    self.adoption_reads.remove(&asid);
                    self.session_open_errors.insert(asid, message);
                }
                Update::Agents(agents) => {
                    self.on_agents(agents);
                    self.restore_tiles();
                }
                Update::ComputerPairingRequested {
                    attempt,
                    url,
                    result,
                } => {
                    if self.pairing_target.is_none()
                        || !self.pairing_busy
                        || self.pairing_attempt != attempt
                    {
                        continue;
                    }
                    self.pairing_busy = false;
                    match result {
                        Ok(offer) => {
                            self.pairing_url_input = TextEdit::new(url);
                            self.pairing_url_input.focused = false;
                            self.pairing_token_input.focused = false;
                            self.pairing_offer = Some(offer);
                            self.pairing_error = None;
                            self.pairing_code_input.clear();
                            self.pairing_code_input.focused = true;
                            self.toast(
                                copy::tr(
                                    self.cfg.general.language,
                                    "Pairing code requested. Check the remote computer.",
                                ),
                                None,
                            );
                        }
                        Err(error) => self.pairing_error = Some(error),
                    }
                }
                Update::ComputerPairingOutcome {
                    attempt,
                    url,
                    result,
                } => {
                    if self.pairing_target.is_none()
                        || !self.pairing_busy
                        || self.pairing_attempt != attempt
                    {
                        continue;
                    }
                    self.pairing_busy = false;
                    match result {
                        Ok(claim) => {
                            self.close_pairing();
                            let server_id = claim.server_id;
                            self.forgotten_computers.remove(&server_id);
                            self.computer_unpair.invalidate(&server_id);
                            self.edit(ConfigEdit::ComputerToken {
                                computer: server_id.clone(),
                                label: claim.server_label,
                                url,
                                token: claim.token,
                                device_id: claim.device_id,
                                transport_key: claim.transport_key,
                            });
                            self.toast(
                                format!(
                                    "{}: {}",
                                    self.computer_name(&server_id),
                                    copy::tr(self.cfg.general.language, "Connected successfully")
                                ),
                                None,
                            );
                            self.connect_computer(server_id);
                        }
                        Err(error) => {
                            self.pairing_error = Some(error);
                            if self.pairing_offer.is_some() && !self.pairing_manual_token_mode {
                                self.pairing_code_input.focused = true;
                            }
                        }
                    }
                }
                Update::AgentSessions { agent, sessions } => {
                    self.listed_agents.insert(agent.clone());
                    let children: HashSet<_> = self
                        .sessions
                        .iter()
                        .filter(|info| self.is_subagent_session(info))
                        .map(|info| info.asid.0.clone())
                        .collect();
                    let keep_active: HashSet<String> = self
                        .sessions
                        .iter()
                        .filter(|s| {
                            s.agent_id == agent
                                && (matches!(
                                    self.activity(s),
                                    Activity::Working | Activity::NeedsYou
                                ) || self.selected.as_deref() == Some(s.asid.0.as_str())
                                    || self.tile_of(&s.asid.0).is_some())
                        })
                        .map(|s| s.asid.0.clone())
                        .collect();
                    self.sessions.retain(|s| {
                        s.agent_id != agent
                            || children.contains(&s.asid.0)
                            || keep_active.contains(&s.asid.0)
                            || self
                                .pending_start
                                .as_ref()
                                .is_some_and(|(pending, _)| pending == &s.asid.0)
                    });
                    self.merge_sessions(sessions);
                    if self.error.as_ref().is_some_and(|e| e.unreachable) {
                        self.error = None;
                    }
                    self.restore_tiles();
                }
                Update::SessionCreated(info, start_token) => {
                    let asid = info.asid.clone();
                    self.merge_sessions(vec![(*info).clone()]);
                    if let Some(token) = start_token {
                        if self
                            .pending_start
                            .as_ref()
                            .is_some_and(|(_, t)| *t == token)
                        {
                            self.adopt_created_session(&asid.0);
                            if self.mode == Mode::Session
                                && self.selected.as_deref() == Some(&asid.0)
                            {
                                // An adoption read still on its way is
                                // dropped by the projection once another
                                // session is the active one.
                                self.adoption_reads.clear();
                                self.send(Command::FocusSession(asid));
                                self.session_opened(&info);
                            } else if self.tile_of(&asid.0).is_some() && self.mode == Mode::Session
                            {
                                self.send(Command::OpenTile(asid));
                            }
                        }
                    } else {
                        self.open_session_current(&asid.0);
                    }
                }
                Update::SessionGone(asid) => {
                    let comp = self.current_computer().to_string();
                    self.pending_deletes.remove(&(comp, asid.clone()));
                    self.evict_session_local(&asid);
                }
                Update::Snapshot(snapshot) => self.on_snapshot(*snapshot, false),
                Update::SnapshotRefresh(snapshot) => self.on_snapshot(*snapshot, true),
                Update::Event(event) => self.apply_event(*event),
                Update::Error(mut err) => {
                    self.compacting_sessions.clear();
                    self.pending_deletes.clear();
                    err.message = crate::model::inbox::clean_error_message(&err.message);
                    self.status = err.message.clone();
                    self.error_at = Some(std::time::Instant::now());
                    self.error = Some(err);
                    HAS_TOASTS.store(true, Ordering::Release);
                }
                Update::Projects { agent, projects } => {
                    self.agent_projects.insert(agent, projects);
                }
                Update::Completions { prefix, entries } => {
                    if prefix == self.folder_query.text.trim() {
                        self.completions = entries;
                    }
                }
                Update::Ui(action) => self.on_action(action),
                Update::Detail { asid, result } => self.on_detail(asid, result),
                Update::RemoteFileLoaded {
                    computer,
                    path,
                    result,
                } => self.remote_file_loaded(&computer, &path, result),
                Update::ComputerPicture { key, picture } => self.picture_loaded(key, picture),
                Update::FileProbed {
                    attempt,
                    computer,
                    probe,
                } => self.file_probed(attempt, &computer, probe),
                Update::ComputerFileLoaded {
                    computer,
                    path,
                    result,
                } => {
                    let language = self.cfg.general.language;
                    let result = result.map_err(|probe| {
                        file_lookup::probe_line(language, &self.computer_name(&computer), &probe)
                    });
                    self.remote_file_loaded(&computer, &path, result)
                }
                Update::AccountLimits { agent, limits } => {
                    self.account_limits_loading.remove(&agent);
                    self.account_limits.insert(agent, limits);
                }
                Update::Earlier {
                    asid,
                    items,
                    exhausted,
                } => {
                    if self.timelines.contains_key(&asid) {
                        self.remember_timeline_lineage(&asid, &items);
                    }
                    if let Some(tl) = self.timelines.get_mut(&asid) {
                        tl.prepend(items, exhausted);
                    }
                }
                Update::TimelineGroupLoaded {
                    asid,
                    group_id,
                    result,
                } => {
                    if let Ok(ref items) = result {
                        if self.timelines.contains_key(&asid) {
                            self.remember_timeline_lineage(&asid, items);
                        }
                    }
                    if let Some(tl) = self.timelines.get_mut(&asid) {
                        tl.on_group_loaded(group_id, result);
                    }
                }
                Update::Composer(update) => self.on_composer(*update),
                Update::Theme(update) => self.on_theme(*update),
                Update::Directories(found) => self.directories.extend(found),
                Update::KnownProjects { agent, projects } => {
                    self.known_projects.insert(agent, projects);
                }
                Update::Diff(stat) => {
                    let patch: String = stat
                        .paths
                        .iter()
                        .map(|f| f.patch.as_str())
                        .filter(|p| !p.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let diff = (!patch.is_empty()).then(|| DiffState::new(parse(&patch)));
                    if self.selected.as_deref() == Some(stat.asid.as_str()) {
                        let keep_path = self
                            .diff
                            .as_ref()
                            .and_then(|d| d.files().get(self.diff_active_file))
                            .map(|f| f.path().to_string())
                            .or_else(|| (!self.status.is_empty()).then(|| self.status.clone()));
                        self.diff = diff;
                        self.diff_stat = stat;
                        if let (Some(d), Some(target)) = (&self.diff, keep_path.as_deref()) {
                            if let Some(idx) = d.file_index(target) {
                                self.diff_active_file = idx;
                            } else if self.diff_active_file >= d.files().len() {
                                self.diff_active_file = 0;
                            }
                        } else {
                            self.diff_active_file = 0;
                        }
                    } else if let Some(slot) = self.parked_slot(&stat.asid.clone()) {
                        slot.diff = diff;
                        slot.diff_stat = stat;
                    }
                }
                Update::DiffFilePatch { asid, file } => {
                    let target_path = file.path.clone();
                    let merge = |stat: &mut DiffStat, f: crate::model::types::DiffFile| {
                        stat.asid = asid.clone();
                        if let Some(existing) = stat.paths.iter_mut().find(|p| p.path == f.path) {
                            *existing = f;
                        } else {
                            stat.paths.push(f);
                        }
                        stat.files = stat.files.max(stat.paths.len());
                        stat.added = stat.paths.iter().map(|p| p.added).sum();
                        stat.removed = stat.paths.iter().map(|p| p.removed).sum();
                        let patch: String = stat
                            .paths
                            .iter()
                            .map(|p| p.patch.as_str())
                            .filter(|p| !p.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n");
                        (!patch.is_empty()).then(|| DiffState::new(parse(&patch)))
                    };
                    if self.selected.as_deref() == Some(asid.as_str()) {
                        let diff = merge(&mut self.diff_stat, file);
                        if let Some(ref d) = diff {
                            if let Some(idx) = d.file_index(&target_path) {
                                self.diff_active_file = idx;
                            }
                        }
                        self.diff = diff;
                    } else if let Some(slot) = self.parked_slot(&asid.clone()) {
                        slot.diff = merge(&mut slot.diff_stat, file);
                    }
                }
                Update::Storage(report) => self.storage = Some(report),
                Update::GatewayStorage {
                    computer_id,
                    result,
                } => {
                    self.gateway_storage.insert(computer_id, result);
                }
                Update::MediaReady => {
                    // Placeholders become pictures: rows measure again.
                    for tl in self.timelines.values_mut() {
                        tl.rev += 1;
                    }
                }
                Update::Tasks { rows, default_cwd } => {
                    self.tasks = rows;
                    self.task_cwd = default_cwd;
                    tasks::listed(self);
                    orchestration::poll_active_gateway_runs(self, true);
                }
                Update::TasksFailed(why) => self.tasks_view.error = Some(why),
                Update::AgentSettingsLoaded(result) => {
                    self.agent_settings.apply_loaded(result);
                    self.reconcile_start_agent();
                }
                Update::AgentSettingWritten { kind, result } => {
                    self.agent_settings.apply_written(kind, result)
                }
                Update::AgentConfigLoaded(result) => self.agent_config.apply_loaded(result),
                Update::TerminalAccessLoaded(result) => self.terminal_access.apply(result),
                Update::AgentConfigWritten { kind, result } => {
                    self.agent_config_written(kind, result)
                }
                Update::McpUpstreamsLoaded { result } => {
                    self.mcp_hub.apply_loaded(result);
                    if let Some(id) = self.mcp_hub.probe_after_sign_in.take() {
                        self.mcp_hub.busy_ids.insert(id.clone());
                        self.send(Command::ProbeMcpUpstream { id });
                    }
                }
                Update::McpUpstreamSaved { id, result } => {
                    if self.mcp_hub.apply_saved(id.clone(), result) {
                        self.mcp_hub.busy_ids.insert(id.clone());
                        self.send(Command::ProbeMcpUpstream { id });
                    }
                }
                Update::McpSignInStarted { id, result } => {
                    if let Some(url) = self.mcp_hub.apply_sign_in_started(id, result) {
                        crate::platform::shell::open_url(&url);
                    }
                }
                Update::McpUpstreamDeleted { id, result } => self.mcp_hub.apply_deleted(id, result),
                Update::McpUpstreamProbed { id, result } => self.mcp_hub.apply_probed(id, result),
                Update::McpUpstreamToolCalled { id, tool, result } => {
                    self.mcp_hub.apply_tool_called(id, tool, result)
                }
                Update::TaskHistory { id, steps } => {
                    self.tasks_view.history.insert(id, steps);
                }
                Update::Descendants { asid, sessions } => {
                    self.descendants_by_root
                        .insert(asid.clone(), sessions.clone());
                    for info in &sessions {
                        self.remember_session_lineage(info);
                        self.remember_subagent_context(
                            &info.asid.0,
                            info.parent_id.as_deref().or(Some(&asid)),
                        );
                    }
                    let matches_selected = self
                        .selected
                        .as_deref()
                        .is_some_and(|sel| sel == asid || self.session_tree_root_id(sel) == asid);
                    if matches_selected {
                        self.descendants = sessions.clone();
                    }
                    let matching_tiles: Vec<usize> = self
                        .tiles
                        .iter()
                        .enumerate()
                        .filter(|(i, tile)| {
                            (*i != self.focus || !matches_selected)
                                && tile.asid.as_deref().is_some_and(|tid| {
                                    tid == asid || self.session_tree_root_id(tid) == asid
                                })
                        })
                        .map(|(i, _)| i)
                        .collect();
                    for idx in matching_tiles {
                        self.tiles[idx].slot.descendants = sessions.clone();
                    }
                }
                Update::SavedPermissions { asid, items } => {
                    if self.selected.as_deref() == Some(asid.as_str()) {
                        self.saved_permissions = items;
                    } else if let Some(slot) = self.parked_slot(&asid) {
                        slot.saved_permissions = items;
                    }
                }
                Update::Shells(rows) => {
                    if self.inspector_shells_expect {
                        self.shells = rows;
                    }
                }
                Update::Worktrees(rows) => {
                    if self.inspector_worktrees_expect {
                        self.worktrees = rows;
                    }
                }
                Update::VcsOverviewLoaded {
                    asid,
                    overview,
                    files,
                } => {
                    self.git_panel_mut(&asid)
                        .apply_overview(&asid, overview, files);
                }
                Update::VcsCommitsLoaded {
                    asid,
                    append,
                    result,
                } => {
                    self.git_panel_mut(&asid)
                        .apply_commits(&asid, append, result);
                }
                Update::VcsPrsLoaded {
                    asid,
                    state,
                    author,
                    append,
                    result,
                } => {
                    if let Ok(ref page) = result {
                        self.index_repo_prs(&asid, page);
                    }
                    self.git_panel_mut(&asid)
                        .apply_prs(&asid, &state, &author, append, result);
                }
                Update::VcsActionResult {
                    asid,
                    action,
                    result,
                } => {
                    if let Some(gp) = self.git_panels.get_mut(&asid) {
                        gp.busy_action = None;
                    }
                    let lang = self.cfg.general.language;
                    match result {
                        Ok(summary) => {
                            if matches!(
                                action.as_str(),
                                "commit" | "commit_push" | "push" | "pull" | "fetch" | "checkout"
                            ) {
                                self.notify(
                                    ToastLevel::Success,
                                    copy::tr(lang, "Git"),
                                    Some(summary),
                                );
                            }
                        }
                        Err(err) => {
                            self.notify(ToastLevel::Error, copy::tr(lang, "Git error"), Some(err));
                        }
                    }
                }
                Update::HubMode(mode) => self.hub_label = mode.to_string(),
                Update::GatewayUpdate(status) => {
                    let lang = self.cfg.general.language;
                    match &status {
                        crate::platform::update::GatewayStatus::Updated { version } => {
                            self.notify(
                                ToastLevel::Success,
                                copy::tr(lang, "Muqun Gateway updated"),
                                Some(format!("v{version}")),
                            );
                        }
                        crate::platform::update::GatewayStatus::InstallFailed { error, .. } => {
                            self.notify(
                                ToastLevel::Error,
                                copy::tr(lang, "Gateway update failed"),
                                (!error.is_empty()).then(|| error.clone()),
                            );
                        }
                        _ => {}
                    }
                    self.gateway_update = status;
                }
                Update::HubLink(down) => self.hub_down = down,
                Update::Search {
                    generation,
                    outcome,
                } => self.on_search(generation, outcome),
                Update::FleetAttention(change) => {
                    if !self.forgotten_computers.contains(&change.computer) {
                        self.on_fleet_attention(*change);
                    }
                }
                Update::FleetAttentionUnavailable(computer) => {
                    if self.forgotten_computers.contains(&computer) {
                        continue;
                    }
                    self.toast(format!("{} · {}", self.computer_name(&computer), copy::tr(self.cfg.general.language, "Gateway update required")), Some(copy::tr(self.cfg.general.language, "Update this computer’s Gateway to recover approvals and questions after reconnecting. Live requests still appear.")));
                }
                Update::FleetLink { computer, state } => {
                    let computer = crate::config::normalize_active_computer(&computer);
                    // A late update for a computer forgotten or no longer paired.
                    if self.forgotten_computers.contains(&computer)
                        || !self.is_computer_paired(&computer)
                    {
                        self.computer_links.remove(&computer);
                        continue;
                    }
                    self.computer_links.insert(computer, state);
                }
                Update::FleetSessions { computer, sessions } => {
                    let computer = crate::config::normalize_active_computer(&computer);
                    if self.forgotten_computers.contains(&computer) {
                        continue;
                    }
                    for info in &sessions {
                        self.remember_session_lineage_on(&computer, info);
                        if !self.has_open_session_on_other_computer(&info.asid.0, &computer) {
                            self.session_computers
                                .insert(info.asid.0.clone(), computer.clone());
                        }
                    }
                    if self.current_computer() == computer {
                        if self.sessions.is_empty() && !sessions.is_empty() {
                            self.sessions = sessions;
                            self.restore_tiles();
                        }
                    } else {
                        let preserved: Vec<AgentSessionInfo> = self
                            .computer_data
                            .get(&computer)
                            .into_iter()
                            .flat_map(|data| data.sessions.iter())
                            .filter(|info| {
                                self.is_subagent_session_on(&computer, info)
                                    || self.session_open_on_computer(&computer, &info.asid.0)
                            })
                            .cloned()
                            .collect();
                        let data = self.computer_data.entry(computer).or_default();
                        data.sessions = sessions;
                        for kept in preserved {
                            if !data.sessions.iter().any(|s| s.asid == kept.asid) {
                                data.sessions.push(kept);
                            }
                        }
                        self.restore_tiles();
                    }
                }
                Update::Voice(event) => self.on_voice(event),
                Update::PluginPackageProgress(request, stage) => {
                    self.plugin_packages.advance(request, stage)
                }
                Update::PluginPackage(request, event, result) => {
                    if !self.plugin_packages.finish(request, &result) {
                        continue;
                    }
                    match result {
                        Ok(id) => {
                            self.plugins.reload_package(&id);
                            if self.plugins.get(&id).is_none() {
                                self.close_plugin_windows(&id);
                            }
                            self.toast("Plugin packages updated", Some(id));
                        }
                        Err(err) => self.notify_diagnostic(
                            event,
                            ToastLevel::Error,
                            "Plugin operation failed",
                            Some(err),
                        ),
                    }
                }
                Update::Runtimes(statuses) => {
                    self.runtime_statuses = statuses;
                }
                Update::RuntimeInstalled {
                    kind,
                    result,
                    event,
                } => {
                    self.runtime_installing.remove(&kind);
                    match result {
                        Ok(status) => {
                            let ver = status.version.clone().map(|v| {
                                format!("v{v} installed in {}", status.managed_dir.display())
                            });
                            if let Some(slot) =
                                self.runtime_statuses.iter_mut().find(|s| s.kind == kind)
                            {
                                *slot = status;
                            } else {
                                self.runtime_statuses.push(status);
                            }
                            self.notify(
                                ToastLevel::Success,
                                format!("Managed {} runtime ready", kind.display_name()),
                                ver,
                            );
                        }
                        Err(err) => {
                            self.notify_diagnostic(
                                event,
                                ToastLevel::Error,
                                format!("Failed to install {}", kind.display_name()),
                                Some(err),
                            );
                        }
                    }
                }
                Update::SessionDraft {
                    key,
                    written,
                    result,
                } => self.on_shared_draft(key, written, result),
                Update::Orchestration {
                    computer,
                    ticket,
                    result,
                }
                | Update::OrchestrationSettingsAnswer {
                    computer,
                    ticket,
                    result,
                } => orchestration::on_gateway_orchestration(self, &computer, ticket, result),
                Update::OrchestrationFeed { computer, live } => {
                    orchestration::on_gateway_feed(self, &computer, live)
                }
                Update::GatewayCapabilities {
                    computer,
                    connection,
                    capabilities,
                } => orchestration::note_gateway_capabilities(
                    self,
                    &computer,
                    connection,
                    &capabilities,
                ),
                Update::OrchestrationSettings { computer, settings } => {
                    orchestration::on_gateway_settings(self, &computer, settings)
                }
                Update::OrchestrationBots { computer, change } => {
                    orchestration::bots::on_frame(self, &computer, &change)
                }
                Update::RemoteGatewayProgress {
                    computer_id,
                    progress,
                } => {
                    if let Some(state) = self.remote_computers.get_mut(&computer_id) {
                        if state.update_operation_id == Some(progress.operation_id)
                            && state.lifecycle
                                == settings::remote_computer::RemoteLifecycleState::Updating
                        {
                            state.update_progress = Some(progress);
                        }
                    }
                }
                Update::RemoteComputerInspected {
                    computer_id,
                    result,
                } => self.on_remote_computer_inspected(computer_id, result),
                Update::RemoteComputerAction {
                    computer_id,
                    action,
                    result,
                } => self.on_remote_computer_action(computer_id, action, result),
            }
        }
        if LAYOUT_DIRTY.swap(false, Ordering::AcqRel) {
            self.persist_layout();
        }
        self.note_busy();
        inbox::note_waiting(self);
        orchestration::poll_active_gateway_runs(self, false);
        self.sync_tray();
    }

    fn on_fleet_attention(&mut self, change: crate::model::fleet_attention::Change) {
        use crate::model::fleet_attention::notice_key;
        let computer = change.computer;
        if let Some(previous) = self.fleet_pending.get(&computer) {
            for prompt in previous {
                if !change.pending.iter().any(|p| p.asid == prompt.asid) {
                    let key = notice_key(&computer, &prompt.asid);
                    crate::platform::notify::withdraw(&key);
                    self.toasts
                        .retain(|t| t.target.as_deref() != Some(key.as_str()));
                }
            }
        }
        self.fleet_pending.insert(computer.clone(), change.pending);
        for attention in change.raised {
            let on_screen = (self.current_computer() == computer
                || self.session_open_on_computer(&computer, &attention.asid))
                && crate::platform::notify::window_focused()
                && self.mode == Mode::Session
                && ((self.selected.as_deref() == Some(attention.asid.as_str())
                    && self.active_session_computer() == computer)
                    || self.tile_of_on(&computer, &attention.asid).is_some());
            if !self.cfg.notifications.enabled || on_screen {
                continue;
            }
            let info = change.info.get(&attention.asid);
            let agent = info.map(|i| self.agent_name(&i.agent_id));
            if let Some(mut notice) = crate::model::notify::compose(
                &attention,
                info,
                agent.as_deref(),
                self.cfg.general.language,
            ) {
                notice.key = notice_key(&computer, &attention.asid);
                notice.title = format!("{} · {}", self.computer_name(&computer), notice.title);
                if notice.waiting {
                    self.toasts
                        .retain(|t| t.target.as_deref() != Some(notice.key.as_str()));
                    self.toast_seq += 1;
                    self.toasts.push(ToastItem {
                        id: self.toast_seq,
                        level: ToastLevel::Warning,
                        title: notice.title.clone(),
                        detail: Some(notice.body.clone()),
                        created_at: std::time::Instant::now(),
                        target: Some(notice.key.clone()),
                    });
                    while self.toasts.len() > MAX_TOASTS {
                        self.toasts.remove(0);
                    }
                    HAS_TOASTS.store(true, Ordering::Release);
                }
                crate::platform::notify::show(notice);
            }
        }
    }

    fn on_theme(&mut self, update: ThemeUpdate) {
        match update {
            ThemeUpdate::Library(list) => self.theme_library = list,
            ThemeUpdate::Gallery(view) => self.theme_gallery = view,
            ThemeUpdate::Preview { id, path } => {
                self.theme_previews.insert(id, path);
            }
            ThemeUpdate::Job { id, job } => {
                let done = matches!(&job, Job::Done { .. });
                self.theme_jobs.insert(id.clone(), job);
                if done && !id.starts_with("import:") {
                    let scheme = self.cfg.appearance.scheme;
                    self.edit(ConfigEdit::ComputerTheme {
                        computer: "local".into(),
                        theme_id: id.clone(),
                    });
                    self.send(Command::ThemeApply(id, scheme));
                }
            }
            ThemeUpdate::SystemRefreshed(applied) => {
                self.omarchy_dark.set(Some(applied.scheme == Scheme::Dark));
                if self.cfg.appearance.theme_id == crate::theme::omarchy::ID
                    && crate::theme::apply::activate(applied).is_ok()
                {
                    self.dark = self.effective_dark();
                }
            }
            ThemeUpdate::SystemModeChanged(dark) => {
                self.omarchy_dark.set(Some(dark));
                self.dark = self.effective_dark();
            }
            ThemeUpdate::Applied(applied) => {
                let (id, scheme) = (applied.manifest.id.clone(), applied.scheme);
                match crate::theme::apply::activate(applied) {
                    Ok(_) => {
                        self.cfg.appearance.theme_id = id.clone();
                        if id != crate::theme::omarchy::ID {
                            self.cfg.appearance.scheme = scheme;
                        }
                        self.dark = self.effective_dark();
                        self.status = format!("Theme: {id}");
                        self.arm_splash(splash::SplashKind::Theme);
                        fx::trigger_theme_reveal();
                    }
                    Err(err) => self.toast("Could not apply theme", Some(format!("{err:#}"))),
                }
            }
            ThemeUpdate::Notice(notice) => {
                self.status = notice.message.clone();
                let detail = notice
                    .error
                    .then(|| "Try again from Settings → Themes".to_string());
                self.toast(notice.message, detail);
            }
        }
    }

    pub fn is_agent_hidden_in_picker(&self, agent: &AgentDiscoveryInfo) -> bool {
        let Some(settings) = self.agent_settings.loaded.as_ref() else {
            return false;
        };
        settings
            .agents
            .iter()
            .find(|entry| entry.id == agent.id || entry.kind == agent.kind)
            .is_some_and(|entry| entry.visibility.as_deref() == Some("hidden"))
    }

    fn preferred_visible_start_agent(&self) -> Option<String> {
        let mut usable: Vec<_> = agents::by_standing(&self.agents)
            .into_iter()
            .filter(|(_, st)| *st == agents::Standing::Usable)
            .map(|(a, _)| a)
            .collect();
        let used = |id: &str| self.sessions.iter().filter(|i| i.agent_id == id).count();
        usable.sort_by_key(|a| std::cmp::Reverse(used(&a.id)));
        usable
            .iter()
            .find(|a| !self.is_agent_hidden_in_picker(a))
            .or_else(|| usable.first())
            .or_else(|| {
                self.agents
                    .iter()
                    .find(|a| a.enabled && !self.is_agent_hidden_in_picker(a))
            })
            .or_else(|| self.agents.iter().find(|a| a.enabled))
            .or_else(|| self.agents.first())
            .map(|a| a.id.clone())
    }

    pub(crate) fn reconcile_start_agent(&mut self) {
        let current = self.agents.iter().find(|a| a.id == self.start_agent);
        let hidden = current.is_some_and(|a| self.is_agent_hidden_in_picker(a));
        let current_usable =
            current.is_some_and(|a| agents::Standing::of(a) == agents::Standing::Usable);
        let has_visible_alternative = self.agents.iter().any(|a| {
            agents::Standing::of(a) == agents::Standing::Usable
                && !self.is_agent_hidden_in_picker(a)
        });
        let auto_upgrade = !self.start_agent_explicit
            && self.cfg.general.last_agent.is_none()
            && !current_usable
            && has_visible_alternative;
        if current.is_some() && !(hidden && has_visible_alternative) && !auto_upgrade {
            return;
        }
        let Some(next) = self.preferred_visible_start_agent() else {
            return;
        };
        if next == self.start_agent {
            return;
        }
        self.start_agent = next;
        self.start_agent_explicit = false;
        self.start_model = None;
        self.start_model_explicit = false;
        self.start_mode = None;
        self.start_catalog = None;
        self.start_catalog_request = 0;
        self.start_catalog_failed = false;
        if !self.start_agent.is_empty() {
            self.send(Command::LoadProjects {
                agent: self.start_agent.clone(),
            });
            self.refresh_start_catalog();
        }
    }

    pub fn open_welcome_guide(&mut self) {
        self.palette = None;
        self.keys_sheet = None;
        self.menu = None;
        self.welcome_step = welcome::WelcomeStep::Agents;
        self.welcome_open = true;
    }

    /// One-click startup auto-configuration: select the best ready coding agent
    /// (preserving an already-usable explicit choice) and pre-fill the project
    /// folder from discovered local sessions when unset, reporting accurately
    /// what changed.
    pub fn auto_configure_discovered_agents(&mut self) {
        let lang = self.cfg.general.language;
        let has_usable = self
            .agents
            .iter()
            .any(|a| agents::Standing::of(a) == agents::Standing::Usable);
        if !has_usable {
            self.toast(
                copy::tr(lang, "No ready coding agent found"),
                Some(copy::tr(
                    lang,
                    "Sign in via terminal or enable an agent in Settings → Agents.",
                )),
            );
            return;
        }
        let current_usable = self
            .agents
            .iter()
            .find(|a| a.id == self.start_agent)
            .is_some_and(|a| {
                agents::Standing::of(a) == agents::Standing::Usable
                    && !self.is_agent_hidden_in_picker(a)
            });
        let mut changed_agent = false;
        if !(self.start_agent_explicit && current_usable) {
            if let Some(best) = self.preferred_visible_start_agent() {
                if best != self.start_agent {
                    self.start_agent = best;
                    self.start_agent_explicit = false;
                    self.start_model = None;
                    self.start_model_explicit = false;
                    self.start_mode = None;
                    self.start_catalog = None;
                    self.start_catalog_request = 0;
                    self.start_catalog_failed = false;
                    self.send(Command::LoadProjects {
                        agent: self.start_agent.clone(),
                    });
                    self.refresh_start_catalog();
                    changed_agent = true;
                }
            }
        }
        let prev_cwd = self.start_cwd.text.clone();
        self.prefill_start_cwd_from_sessions();
        let changed_cwd = self.start_cwd.text != prev_cwd;
        let chosen_name = agents::name(&self.start_agent, &self.agents);
        if changed_agent || changed_cwd {
            self.toast(
                copy::tr(lang, "Agents auto-configured"),
                Some(format!("{}: {chosen_name}", copy::tr_ref(lang, "Default"))),
            );
        } else {
            self.toast(
                copy::tr(lang, "Ready to start"),
                Some(format!("{}: {chosen_name}", copy::tr_ref(lang, "Default"))),
            );
        }
    }

    fn prefill_start_cwd_from_sessions(&mut self) {
        if self.start_cwd_explicit
            || !self.cfg.general.last_cwd.is_empty()
            || self.cfg.general.default_cwd.is_some()
            || !matches!(self.current_computer(), "" | "self" | "local")
        {
            return;
        }
        let home = dirs::home_dir().map(|p| p.display().to_string());
        let current = self.start_cwd.text.trim();
        let is_default_home =
            current.is_empty() || current == "~" || home.as_deref().is_some_and(|h| current == h);
        if !is_default_home {
            return;
        }
        if let Some(dir) = self
            .sessions
            .iter()
            .filter_map(|s| s.directory.as_deref())
            .map(str::trim)
            .find(|d| !d.is_empty() && home.as_deref().is_none_or(|h| *d != h))
            .map(str::to_owned)
        {
            self.start_cwd = TextEdit::new(dir);
            self.refresh_start_catalog();
        }
    }

    fn on_agents(&mut self, agents: Vec<AgentDiscoveryInfo>) {
        self.status = format!("{} agent(s) discovered", agents.len());
        let first = !self.agents_seen;
        self.agents_seen = true;
        self.agents = agents;
        let current = self.agents.iter().find(|a| a.id == self.start_agent);
        let known = current.is_some();
        let current_usable =
            current.is_some_and(|a| agents::Standing::of(a) == agents::Standing::Usable);
        let has_usable = self.agents.iter().any(|a| {
            agents::Standing::of(a) == agents::Standing::Usable
                && !self.is_agent_hidden_in_picker(a)
        });
        let current_hidden = current.is_some_and(|a| self.is_agent_hidden_in_picker(a))
            && self
                .agents
                .iter()
                .any(|a| a.enabled && !self.is_agent_hidden_in_picker(a));
        let auto_upgrade = !self.start_agent_explicit
            && self.cfg.general.last_agent.is_none()
            && !current_usable
            && has_usable;
        let switched_agent = if !known || current_hidden || auto_upgrade {
            self.start_agent_explicit = false;
            self.start_model = None;
            self.start_model_explicit = false;
            self.start_mode = None;
            self.start_catalog = None;
            self.start_catalog_request = 0;
            self.start_catalog_failed = false;
            let next = self.preferred_visible_start_agent().unwrap_or_default();
            let changed = next != self.start_agent;
            self.start_agent = next;
            changed
        } else {
            false
        };
        if first {
            if self.start_cwd.text.is_empty() {
                let cwd = self.start_default_directory(&self.start_agent);
                self.start_cwd = TextEdit::new(cwd.display().to_string());
            }
            self.prefill_start_cwd_from_sessions();
            if !self.start_agent.is_empty() {
                self.send(Command::LoadProjects {
                    agent: self.start_agent.clone(),
                });
                self.refresh_start_catalog();
            }
            // The Shepherd settings of this computer and of the one shown.
            orchestration::ensure_settings_read(self);
            orchestration::bots::ensure_shown_read(self);
        } else if !self.start_agent.is_empty()
            && (switched_agent || (self.start_catalog.is_none() && self.start_catalog_request == 0))
        {
            if switched_agent {
                self.send(Command::LoadProjects {
                    agent: self.start_agent.clone(),
                });
            }
            self.refresh_start_catalog();
        }
        if !self.agent_settings.loading && self.agent_settings.loaded.is_none() {
            self.refresh_agent_settings();
        }
        self.refresh_account_limits(false);
        orchestration::ensure_gateway_synced(self);
    }

    fn merge_sessions(&mut self, incoming: Vec<AgentSessionInfo>) {
        let computer = self.current_computer().to_string();
        self.merge_sessions_on(&computer, incoming);
    }

    pub(in crate::ui) fn clear_session_prompt_suggestion(&mut self, asid: &str) {
        if let Some(slot) = self.sessions.iter_mut().find(|s| s.asid.0 == asid) {
            slot.prompt_suggestion = None;
        }
        for data in self.computer_data.values_mut() {
            if let Some(slot) = data.sessions.iter_mut().find(|s| s.asid.0 == asid) {
                slot.prompt_suggestion = None;
            }
        }
    }

    pub(in crate::ui) fn evict_session_local(&mut self, asid: &str) {
        self.sessions.retain(|s| s.asid.0 != asid);
        self.waiting_perms.remove(asid);
        self.waiting_forms.remove(asid);
        if let Some(i) = self.tile_of(asid) {
            if self.in_split() {
                self.close_tile(i);
            }
        }
        self.timelines.remove(asid);
        if self.selected.as_deref() == Some(asid) {
            self.selected = None;
            self.mode = Mode::Home;
        }
    }

    /// Optimistically remove `asid` on `computer` at once so the sidebar and
    /// open tiles reflect `Delete` with zero lag, while dispatching
    /// [`Command::DeleteSession`] to the owning hub in the background.
    pub(in crate::ui) fn delete_session_on(&mut self, computer: &str, asid: &str) {
        let comp = crate::config::normalize_active_computer(computer);
        self.pending_deletes
            .insert((comp.clone(), asid.to_owned()), std::time::Instant::now());
        self.sync_session_computer(&comp, asid);
        if comp == self.current_computer() {
            self.evict_session_local(asid);
        } else {
            if let Some(data) = self.computer_data.get_mut(&comp) {
                data.sessions.retain(|s| s.asid.0 != asid);
            }
            if self.session_open_on_computer(&comp, asid) {
                self.waiting_perms.remove(asid);
                self.waiting_forms.remove(asid);
                if let Some(i) = self.tile_of_on(&comp, asid) {
                    if self.in_split() {
                        self.close_tile(i);
                    }
                }
                self.timelines.remove(asid);
                if !self.in_split()
                    && self.selected.as_deref() == Some(asid)
                    && self.active_session_computer() == comp
                {
                    self.selected = None;
                    self.mode = Mode::Home;
                }
            }
        }
        self.send(Command::DeleteSession(AgentSessionId(asid.to_owned())));
    }

    pub(super) fn merge_sessions_on(&mut self, computer: &str, incoming: Vec<AgentSessionInfo>) {
        const DELETE_GRACE: std::time::Duration = std::time::Duration::from_secs(15);
        let now = std::time::Instant::now();
        self.pending_deletes
            .retain(|_, deleted_at| now.saturating_duration_since(*deleted_at) < DELETE_GRACE);
        let computer = crate::config::normalize_active_computer(computer);
        let is_current = computer == self.current_computer();
        for mut info in incoming {
            if self
                .pending_deletes
                .contains_key(&(computer.clone(), info.asid.0.clone()))
            {
                continue;
            }
            if let Some(preserved) = self.orchestration.preserved_titles.get(&info.asid.0) {
                // A fresh session title is authoritative, including renames
                // from another device. Preserve only against legacy internal
                // orchestration labels, never against the Gateway's title.
                let title = info.title.trim();
                if title.is_empty()
                    || title == info.asid.0
                    || title.starts_with("[Shepherd ")
                    || title.starts_with("[MAO ")
                {
                    info.title = preserved.clone();
                } else {
                    self.orchestration
                        .preserved_titles
                        .insert(info.asid.0.clone(), title.to_string());
                }
            }
            let model_key = (computer.clone(), info.asid.0.clone());
            if let Some(staged) = self.staged_session_models.get(&model_key).cloned() {
                if info.model.as_ref() == Some(&staged)
                    && !self.deferred_model_switches.contains_key(&model_key)
                {
                    self.staged_session_models.remove(&model_key);
                } else {
                    info.model = Some(staged);
                }
            }
            self.flush_deferred_model_switch(&computer, &info.asid.0, info.status);
            self.remember_session_lineage_on(&computer, &info);
            if !self.has_open_session_on_other_computer(&info.asid.0, &computer) {
                self.session_computers
                    .insert(info.asid.0.clone(), computer.clone());
            }
            let mut moved_from_directory = None;
            let target = if is_current {
                &mut self.sessions
            } else {
                &mut self
                    .computer_data
                    .entry(computer.clone())
                    .or_default()
                    .sessions
            };
            match target.iter_mut().find(|s| s.asid.0 == info.asid.0) {
                Some(slot) => {
                    if slot.directory != info.directory {
                        moved_from_directory = slot.directory.clone();
                    }
                    *slot = info.clone();
                }
                None => target.push(info.clone()),
            }
            if moved_from_directory.is_some() {
                self.on_session_directory_changed(&computer, &info);
            }
        }
        let target = if is_current {
            &mut self.sessions
        } else {
            &mut self.computer_data.entry(computer).or_default().sessions
        };
        target.sort_by_key(|s| std::cmp::Reverse(s.updated_ms));
        target.truncate(SESSIONS_KEPT);
        if is_current {
            self.prefill_start_cwd_from_sessions();
            if !self.start_agent_explicit && self.cfg.general.last_agent.is_none() {
                if let Some(best) = self.preferred_visible_start_agent() {
                    if best != self.start_agent && self.sessions.iter().any(|s| s.agent_id == best)
                    {
                        self.start_agent = best;
                        self.start_model = None;
                        self.start_model_explicit = false;
                        self.start_mode = None;
                        self.start_catalog = None;
                        self.start_catalog_request = 0;
                        self.start_catalog_failed = false;
                        self.send(Command::LoadProjects {
                            agent: self.start_agent.clone(),
                        });
                        self.refresh_start_catalog();
                    }
                }
            }
        }
    }

    fn on_session_directory_changed(&mut self, computer: &str, info: &AgentSessionInfo) {
        let asid = info.asid.0.as_str();
        let open =
            self.session_open_on_computer(computer, asid) || self.selected.as_deref() == Some(asid);
        if !open {
            return;
        }
        self.git_panels.remove(asid);
        self.refresh_git_panel_for(asid, false);
        self.refresh_activity_panel_for(asid);
        self.request_session_catalog(info);
        self.file_hits.clear();
        self.mention_file_tokens.clear();
    }

    pub(super) fn adopt_created_session(&mut self, asid: &str) {
        // Migrate optimistic pending session created from home composer if present.
        if let Some((pending_asid, _)) = self.pending_start.take() {
            self.sessions.retain(|s| s.asid.0 != pending_asid);
            if let Some(timeline) = self.timelines.remove(&pending_asid) {
                self.timelines.entry(asid.to_owned()).or_insert(timeline);
            }
            if let Some(pending_echoes) = self.echoes.remove(&pending_asid) {
                let list = self.echoes.entry(asid.to_owned()).or_default();
                for echo in pending_echoes {
                    if !list.iter().any(|e| e.token == echo.token) {
                        list.push(echo);
                    }
                }
            }
            if let Some(pending_history) = self.session_prompt_history.remove(&pending_asid) {
                let target_list = self
                    .session_prompt_history
                    .entry(asid.to_owned())
                    .or_default();
                for entry in pending_history {
                    if target_list.last() != Some(&entry) {
                        target_list.push(entry);
                    }
                }
                let snapshot = target_list.clone();
                self.edit(ConfigEdit::SessionPromptHistory {
                    scope: asid.to_owned(),
                    entries: snapshot,
                });
                self.edit(ConfigEdit::SessionPromptHistory {
                    scope: pending_asid.clone(),
                    entries: Vec::new(),
                });
            }
            if self.selected.as_deref() == Some(pending_asid.as_str()) {
                self.selected = Some(asid.to_owned());
                if self.catalog.is_none() {
                    self.catalog = self.start_catalog.clone();
                }
            }
            for tile in &mut self.tiles {
                if tile.asid.as_deref() == Some(pending_asid.as_str()) {
                    tile.asid = Some(asid.to_owned());
                    tile.content = TileContent::Session(asid.to_owned());
                }
            }
            self.sync_watch();
            self.persist_tiles();
        }
    }

    fn on_snapshot(
        &mut self,
        snapshot: muqun_gateway::agents::ports::AgentSessionSnapshot,
        refresh: bool,
    ) {
        let computer = self.current_computer().to_string();
        self.on_snapshot_on(&computer, snapshot, refresh);
    }

    fn on_snapshot_on(
        &mut self,
        computer: &str,
        snapshot: muqun_gateway::agents::ports::AgentSessionSnapshot,
        refresh: bool,
    ) {
        let computer = crate::config::normalize_active_computer(computer);
        self.session_open_errors.remove(&snapshot.info.asid.0);
        let asid = snapshot.info.asid.0.clone();
        // Navigation belongs to the action that opened a pane. A delayed read can
        // update its existing pane, but cannot claim the current Home submission.
        let selected =
            self.selected.as_deref() == Some(&asid) && self.active_session_computer() == computer;
        let in_tile = self.tile_of_on(&computer, &asid).is_some();
        let tracked = self.orchestration.is_tracked(&asid);
        // An adoption read is its first snapshot and, on the warm path, the
        // refresh that follows it; it ends with them, applied or not.
        let stage = self.adoption_reads.remove(&asid);
        let adoption_read = match (stage, refresh) {
            (Some(AdoptionRead::Read), false) | (Some(AdoptionRead::Refresh), true) => true,
            // A refresh of an earlier open: the adoption read is still due.
            (Some(AdoptionRead::Read), true) => {
                self.adoption_reads.insert(asid.clone(), AdoptionRead::Read);
                false
            }
            _ => false,
        };
        if !selected && !in_tile && !tracked {
            return;
        }
        if adoption_read && !refresh {
            self.adoption_reads
                .insert(asid.clone(), AdoptionRead::Refresh);
        }
        let focused = selected && self.mode == Mode::Session;
        let first_read = !self.timelines.contains_key(&asid);
        self.merge_sessions_on(&computer, vec![snapshot.info.clone()]);
        if selected || in_tile {
            self.track_shared_draft(&computer, &asid);
        }
        self.remember_timeline_lineage(&asid, &snapshot.timeline);
        let count = snapshot.timeline.len();
        let flat = self.cfg.general.flat_tool_calls;
        let tl = self.timelines.entry(asid.clone()).or_default();
        tl.flat = flat;
        // The read after a Shepherd start races the rows streaming in: a row
        // (or a row's update) newer than the read that already arrived is
        // kept, not wiped. Put back by id, it replaces the read's older
        // version in place.
        let newer: Vec<_> = if adoption_read {
            tl.items
                .iter()
                .filter(|i| i.seq > snapshot.seq)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        tl.replace(snapshot.timeline);
        if !newer.is_empty() {
            tl.upsert_with_groups(newer, Vec::new());
        }
        self.echo_rows(&asid);
        self.waiting_perms
            .insert(asid.clone(), snapshot.permissions);
        self.waiting_forms.insert(asid.clone(), snapshot.forms);
        let queue = InboxItem::list(&snapshot.inbox);
        self.apply_session_inbox_on(&computer, &asid, queue, snapshot.seq);
        if tracked {
            orchestration::on_session_status(self, &asid, snapshot.info.status);
        }
        if !focused {
            return;
        }
        self.status = format!("{count} messages");
        if self.current_computer() == computer && self.error.as_ref().is_some_and(|e| e.unreachable)
        {
            self.error = None;
        }
        if first_read {
            self.session_opened(&snapshot.info);
        }
    }

    #[cfg(test)]
    pub(super) fn apply_session_inbox(&mut self, asid: &str, items: Vec<InboxItem>, seq: u64) {
        let comp = self
            .computer_of_session(asid)
            .unwrap_or_else(|| self.current_computer().to_string());
        self.apply_session_inbox_on(&comp, asid, items, seq);
    }

    fn apply_session_inbox_on(
        &mut self,
        computer: &str,
        asid: &str,
        items: Vec<InboxItem>,
        seq: u64,
    ) {
        let computer = crate::config::normalize_active_computer(computer);
        let is_selected =
            self.selected.as_deref() == Some(asid) && self.active_session_computer() == computer;
        if !is_selected && self.tile_of_on(&computer, asid).is_none() {
            return;
        }
        if !self
            .timelines
            .entry(asid.to_string())
            .or_default()
            .apply_inbox(&items, seq)
        {
            return;
        }
        self.echo_inbox(asid, &items);
        if is_selected {
            self.queue = items;
        } else if let Some(slot) = self.parked_slot_on(&computer, asid) {
            slot.queue = items;
        }
    }

    pub(super) fn apply_event(&mut self, event: AgentDomainEvent) {
        let computer = self.current_computer().to_string();
        self.apply_event_on(&computer, event);
    }

    fn apply_event_on(&mut self, computer: &str, event: AgentDomainEvent) {
        let computer = crate::config::normalize_active_computer(computer);
        let is_focused = |s: &Self, asid: &AgentSessionId| {
            s.selected.as_deref() == Some(asid.0.as_str())
                && s.active_session_computer() == computer
        };
        match event {
            AgentDomainEvent::TimelineUpsert {
                asid,
                mut items,
                mut groups,
                ..
            } => {
                if !self.timelines.contains_key(&asid.0) {
                    return;
                }
                // Remote Gateways already ran `attach_to_event` before sending
                // the WS frame. Running `enrich_timeline` on the UI thread for a
                // remote computer would run blocking `std::fs::canonicalize`
                // against another machine's paths on every streamed delta.
                let is_remote = Self::is_remote_computer_id(&computer);
                if !is_remote {
                    let directory = self
                        .session_on_computer(&computer, &asid.0)
                        .and_then(|s| s.directory.as_deref())
                        .map(str::to_owned);
                    muqun_gateway::agents::message_images::enrich_timeline(
                        &asid.0,
                        directory.as_deref(),
                        &mut items,
                    );
                    if !groups.is_empty() {
                        muqun_gateway::agents::message_images::enrich_timeline(
                            &asid.0,
                            directory.as_deref(),
                            &mut groups,
                        );
                    }
                }
                self.remember_timeline_lineage(&asid.0, &items);
                if !groups.is_empty() {
                    self.remember_timeline_lineage(&asid.0, &groups);
                }
                let mut open_unloaded_gid = None;
                if let Some(tl) = self.timelines.get_mut(&asid.0) {
                    tl.upsert_with_groups(items, groups);
                    open_unloaded_gid = tl
                        .flipped
                        .iter()
                        .find_map(|k| tl.needs_group_load(k).then(|| k.clone()));
                }
                if let Some(gid) = open_unloaded_gid {
                    self.sync_session_computer(&computer, &asid.0);
                    self.request_group_items(&asid.0, &gid);
                }
                self.echo_rows(&asid.0);
            }
            AgentDomainEvent::TimelineRemoved { asid, ids, .. } => {
                if let Some(tl) = self.timelines.get_mut(&asid.0) {
                    tl.remove(&ids);
                }
            }
            AgentDomainEvent::SessionUpdated { info, .. } => {
                self.merge_sessions_on(&computer, vec![*info]);
            }
            AgentDomainEvent::StatusChanged {
                asid,
                status,
                error,
                ..
            } => {
                let mut started_new_turn = false;
                let sessions = if computer == self.current_computer() {
                    Some(&mut self.sessions)
                } else {
                    self.computer_data
                        .get_mut(&computer)
                        .map(|d| &mut d.sessions)
                };
                if let Some(slot) =
                    sessions.and_then(|list| list.iter_mut().find(|s| s.asid == asid))
                {
                    started_new_turn = slot.status != AgentSessionStatus::Busy
                        && status == AgentSessionStatus::Busy;
                    slot.status = status;
                }
                if started_new_turn {
                    let key = (computer.clone(), asid.0.clone());
                    if !self.deferred_model_switches.contains_key(&key) {
                        self.staged_session_models.remove(&key);
                    }
                }
                self.flush_deferred_model_switch(&computer, &asid.0, status);
                orchestration::on_session_status(self, &asid.0, status);
                if let Some(err) = error {
                    // Only surface a global toast when the user's currently
                    // focused session permanently fails; background Bot sessions
                    // and transient `Retry` upstream hiccups render inline on
                    // their own session card without interrupting other chats.
                    if status == AgentSessionStatus::Failed
                        && self.selected.as_deref() == Some(asid.0.as_str())
                        && computer == self.active_session_computer()
                    {
                        let message = crate::model::inbox::clean_error_message(&err.message);
                        self.error_at = Some(std::time::Instant::now());
                        self.error = Some(UiError {
                            message,
                            detail: Some(err.name),
                            unreachable: false,
                        });
                        HAS_TOASTS.store(true, Ordering::Release);
                    }
                }
            }
            AgentDomainEvent::PermissionPending { asid, request, .. } => {
                let list = self.waiting_perms.entry(asid.0).or_default();
                if !list.iter().any(|p| p.id == request.id) {
                    list.push(request);
                }
            }
            AgentDomainEvent::PermissionResolved {
                asid, request_id, ..
            } => {
                if let Some(list) = self.waiting_perms.get_mut(&asid.0) {
                    list.retain(|p| p.id != request_id);
                }
            }
            AgentDomainEvent::FormPending { asid, request, .. } => {
                let list = self.waiting_forms.entry(asid.0).or_default();
                if !list.iter().any(|f| f.id == request.id) {
                    list.push(request);
                }
            }
            AgentDomainEvent::FormResolved { asid, form_id, .. } => {
                if let Some(list) = self.waiting_forms.get_mut(&asid.0) {
                    list.retain(|f| f.id != form_id);
                }
                self.form_inputs
                    .retain(|k, _| !k.starts_with(&format!("{form_id}/")));
            }
            AgentDomainEvent::CompactionChanged { asid, status, .. } => {
                match status {
                    muqun_gateway::agents::CompactionStatus::Started
                    | muqun_gateway::agents::CompactionStatus::Running => {
                        self.compacting_sessions.insert(asid.0.clone());
                    }
                    muqun_gateway::agents::CompactionStatus::Completed
                    | muqun_gateway::agents::CompactionStatus::Failed => {
                        self.compacting_sessions.remove(&asid.0);
                    }
                }
                if is_focused(self, &asid) {
                    self.status = format!("Compaction {status:?}").to_lowercase();
                }
            }
            AgentDomainEvent::RevertChanged { asid, revert, .. } => {
                if is_focused(self, &asid) {
                    self.revert_staged = revert.is_some();
                } else if let Some(slot) = self.parked_slot_on(&computer, &asid.0) {
                    slot.revert_staged = revert.is_some();
                }
            }
            AgentDomainEvent::InboxChanged { asid, items, seq } => {
                self.apply_session_inbox_on(&computer, &asid.0, InboxItem::list(&items), seq);
            }
            AgentDomainEvent::WorktreeChanged { .. } => {
                if (self.right_open && self.active_plugin_drawer.as_deref() == Some("git"))
                    || self.tile_of_plugin("git").is_some()
                {
                    self.refresh_git_panel(false);
                }
            }
            AgentDomainEvent::Resync { asid, .. } => {
                if asid.0.is_empty() {
                    let tiled: Vec<String> = self
                        .tiles
                        .iter()
                        .enumerate()
                        .filter_map(|(i, t)| {
                            (self.tile_computer(i) == computer)
                                .then(|| t.asid.clone())
                                .flatten()
                        })
                        .collect();
                    if !tiled.is_empty() {
                        for tid in tiled {
                            if self.selected.as_deref() == Some(tid.as_str())
                                && self.active_session_computer() == computer
                            {
                                self.sync_session_computer(&computer, &tid);
                                self.send(Command::OpenSession(AgentSessionId(tid)));
                            } else {
                                self.send_open_tile(Some(&computer), &tid);
                            }
                        }
                    } else if self.active_session_computer() == computer {
                        if let Some(open) = self.selected.clone() {
                            self.sync_session_computer(&computer, &open);
                            self.send(Command::OpenSession(AgentSessionId(open)));
                        }
                    }
                } else if is_focused(self, &asid) {
                    self.sync_session_computer(&computer, &asid.0);
                    self.send(Command::OpenSession(asid));
                } else if self.tile_of_on(&computer, &asid.0).is_some() {
                    self.send_open_tile(Some(&computer), &asid.0);
                }
            }
        }
    }

    fn apply_background_receipt(&mut self, computer: &str, update: Update) {
        let computer = crate::config::normalize_active_computer(computer);
        match update {
            Update::Composer(composer) => {
                if let ComposerUpdate::Submitted { token, .. }
                | ComposerUpdate::HandedOff { token, .. } = *composer
                {
                    let matches_live = self.echoes.values().flatten().any(|e| e.token == token)
                        || self.pending_submit.is_some_and(|(p, _)| p == token)
                        || self
                            .pending_start
                            .as_ref()
                            .is_some_and(|(_, p)| *p == token);
                    if matches_live {
                        self.on_composer_on(&computer, *composer);
                        return;
                    }
                }
                self.computer_data
                    .entry(computer)
                    .or_default()
                    .pending_receipts
                    .push(Update::Composer(composer));
            }
            Update::SessionCreated(info, start_token) => {
                if let Some(token) = start_token {
                    let matches_pending = self
                        .pending_start
                        .as_ref()
                        .is_some_and(|(_, t)| *t == token);
                    if matches_pending {
                        let asid = info.asid.clone();
                        self.merge_sessions_on(&computer, vec![(*info).clone()]);
                        self.adopt_created_session(&asid.0);
                        if self.mode == Mode::Session && self.selected.as_deref() == Some(&asid.0) {
                            self.sync_session_computer(&computer, &asid.0);
                            self.adoption_reads.clear();
                            self.send(Command::FocusSession(asid));
                            self.session_opened(&info);
                        } else if self.tile_of_on(&computer, &asid.0).is_some()
                            && self.mode == Mode::Session
                        {
                            self.send_open_tile(Some(&computer), &asid.0);
                        }
                        return;
                    }
                } else if self.has_any_open_session_on(&computer) {
                    // ForkSession on a cross-computer split tile opens the fork right beside it!
                    let asid = info.asid.0.clone();
                    self.merge_sessions_on(&computer, vec![(*info).clone()]);
                    self.open_in_tile_on(&computer, &asid);
                    return;
                }
                self.computer_data
                    .entry(computer)
                    .or_default()
                    .pending_receipts
                    .push(Update::SessionCreated(info, start_token));
            }
            other => {
                self.computer_data
                    .entry(computer)
                    .or_default()
                    .pending_receipts
                    .push(other);
            }
        }
    }

    fn apply_background_computer_update(&mut self, computer: &str, update: Update) {
        let computer = crate::config::normalize_active_computer(computer);
        match update {
            Update::Agents(agents) => {
                self.computer_data.entry(computer).or_default().agents = agents;
                self.restore_tiles();
            }
            Update::AgentSessions { agent, sessions } => {
                let children: HashSet<String> = self
                    .computer_data
                    .get(&computer)
                    .into_iter()
                    .flat_map(|data| &data.sessions)
                    .filter(|info| self.is_subagent_session_on(&computer, info))
                    .map(|info| info.asid.0.clone())
                    .collect();
                let keep_open: HashSet<String> = self
                    .computer_data
                    .get(&computer)
                    .into_iter()
                    .flat_map(|data| &data.sessions)
                    .filter(|s| {
                        s.agent_id == agent
                            && (matches!(
                                self.activity_on(&computer, s),
                                Activity::Working | Activity::NeedsYou
                            ) || self.session_open_on_computer(&computer, &s.asid.0))
                    })
                    .map(|s| s.asid.0.clone())
                    .collect();
                if let Some(data) = self.computer_data.get_mut(&computer) {
                    data.sessions.retain(|s| {
                        s.agent_id != agent
                            || children.contains(&s.asid.0)
                            || keep_open.contains(&s.asid.0)
                    });
                }
                self.merge_sessions_on(&computer, sessions);
                self.restore_tiles();
            }
            Update::Snapshot(snapshot) | Update::SnapshotRefresh(snapshot) => {
                if self.session_open_on_computer(&computer, &snapshot.info.asid.0)
                    || self.orchestration.is_tracked(&snapshot.info.asid.0)
                {
                    self.on_snapshot_on(&computer, *snapshot, false);
                }
            }
            Update::Event(event) => {
                let should_apply = match &*event {
                    AgentDomainEvent::SessionUpdated { .. }
                    | AgentDomainEvent::StatusChanged { .. } => true,
                    AgentDomainEvent::Resync { asid, .. } => {
                        if asid.0.is_empty() {
                            self.has_any_open_session_on(&computer)
                        } else {
                            self.session_open_on_computer(&computer, &asid.0)
                        }
                    }
                    AgentDomainEvent::WorktreeChanged { .. } => {
                        self.has_any_open_session_on(&computer)
                    }
                    AgentDomainEvent::TimelineUpsert { asid, .. }
                    | AgentDomainEvent::TimelineRemoved { asid, .. }
                    | AgentDomainEvent::PermissionPending { asid, .. }
                    | AgentDomainEvent::PermissionResolved { asid, .. }
                    | AgentDomainEvent::FormPending { asid, .. }
                    | AgentDomainEvent::FormResolved { asid, .. }
                    | AgentDomainEvent::CompactionChanged { asid, .. }
                    | AgentDomainEvent::RevertChanged { asid, .. }
                    | AgentDomainEvent::InboxChanged { asid, .. } => {
                        self.session_open_on_computer(&computer, &asid.0)
                    }
                };
                if should_apply {
                    self.apply_event_on(&computer, *event);
                }
            }
            Update::SessionOpenFailed { asid, message } => {
                if self.session_open_on_computer(&computer, &asid) {
                    self.session_open_errors.insert(asid, message);
                }
            }
            Update::SessionGone(asid) => {
                self.pending_deletes
                    .remove(&(computer.clone(), asid.clone()));
                if let Some(data) = self.computer_data.get_mut(&computer) {
                    data.sessions.retain(|s| s.asid.0 != asid);
                }
                if self.session_open_on_computer(&computer, &asid) {
                    self.waiting_perms.remove(&asid);
                    self.waiting_forms.remove(&asid);
                    if let Some(i) = self.tile_of_on(&computer, &asid) {
                        if self.in_split() {
                            self.close_tile(i);
                        }
                    }
                    self.timelines.remove(&asid);
                    if !self.in_split()
                        && self.selected.as_deref() == Some(asid.as_str())
                        && self.active_session_computer() == computer
                    {
                        self.selected = None;
                        self.mode = Mode::Home;
                    }
                }
            }
            Update::Earlier {
                asid,
                items,
                exhausted,
            } => {
                if self.session_open_on_computer(&computer, &asid) {
                    self.remember_timeline_lineage(&asid, &items);
                    if let Some(tl) = self.timelines.get_mut(&asid) {
                        tl.prepend(items, exhausted);
                    }
                }
            }
            Update::TimelineGroupLoaded {
                asid,
                group_id,
                result,
            } => {
                if self.session_open_on_computer(&computer, &asid) {
                    if let Ok(ref items) = result {
                        self.remember_timeline_lineage(&asid, items);
                    }
                    if let Some(tl) = self.timelines.get_mut(&asid) {
                        tl.on_group_loaded(group_id, result);
                    }
                }
            }
            Update::Detail { asid, result } => {
                if self.session_open_on_computer(&computer, &asid) {
                    self.on_detail(asid, result);
                }
            }
            Update::Diff(stat) => {
                if self.session_open_on_computer(&computer, &stat.asid) {
                    let patch: String = stat
                        .paths
                        .iter()
                        .map(|f| f.patch.as_str())
                        .filter(|p| !p.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let diff = (!patch.is_empty()).then(|| DiffState::new(parse(&patch)));
                    let is_focused = self.selected.as_deref() == Some(stat.asid.as_str())
                        && self.active_session_computer() == computer;
                    if is_focused {
                        let keep_path = self
                            .diff
                            .as_ref()
                            .and_then(|d| d.files().get(self.diff_active_file))
                            .map(|f| f.path().to_string())
                            .or_else(|| (!self.status.is_empty()).then(|| self.status.clone()));
                        self.diff = diff;
                        self.diff_stat = stat;
                        if let (Some(d), Some(target)) = (&self.diff, keep_path.as_deref()) {
                            if let Some(idx) = d.file_index(target) {
                                self.diff_active_file = idx;
                            } else if self.diff_active_file >= d.files().len() {
                                self.diff_active_file = 0;
                            }
                        } else {
                            self.diff_active_file = 0;
                        }
                    } else if let Some(slot) = self.parked_slot_on(&computer, &stat.asid.clone()) {
                        slot.diff = diff;
                        slot.diff_stat = stat;
                    }
                }
            }
            Update::DiffFilePatch { asid, file } => {
                if self.session_open_on_computer(&computer, &asid) {
                    let target_path = file.path.clone();
                    let merge = |stat: &mut DiffStat, f: crate::model::types::DiffFile| {
                        stat.asid = asid.clone();
                        if let Some(existing) = stat.paths.iter_mut().find(|p| p.path == f.path) {
                            *existing = f;
                        } else {
                            stat.paths.push(f);
                        }
                        stat.files = stat.files.max(stat.paths.len());
                        stat.added = stat.paths.iter().map(|p| p.added).sum();
                        stat.removed = stat.paths.iter().map(|p| p.removed).sum();
                        let patch: String = stat
                            .paths
                            .iter()
                            .map(|p| p.patch.as_str())
                            .filter(|p| !p.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n");
                        (!patch.is_empty()).then(|| DiffState::new(parse(&patch)))
                    };
                    let is_focused = self.selected.as_deref() == Some(asid.as_str())
                        && self.active_session_computer() == computer;
                    if is_focused {
                        let diff = merge(&mut self.diff_stat, file);
                        if let Some(ref d) = diff {
                            if let Some(idx) = d.file_index(&target_path) {
                                self.diff_active_file = idx;
                            }
                        }
                        self.diff = diff;
                    } else if let Some(slot) = self.parked_slot_on(&computer, &asid.clone()) {
                        slot.diff = merge(&mut slot.diff_stat, file);
                    }
                }
            }
            Update::Descendants { asid, sessions } => {
                let open_matches = self.session_open_on_computer(&computer, &asid)
                    || self.tiles.iter().enumerate().any(|(i, t)| {
                        self.tile_computer(i) == computer
                            && t.asid
                                .as_deref()
                                .is_some_and(|tid| self.session_tree_root_id(tid) == asid)
                    });
                if open_matches {
                    self.descendants_by_root
                        .insert(asid.clone(), sessions.clone());
                    for info in &sessions {
                        self.remember_session_lineage_on(&computer, info);
                        self.remember_subagent_context(
                            &info.asid.0,
                            info.parent_id.as_deref().or(Some(&asid)),
                        );
                    }
                    let matches_selected = self.active_session_computer() == computer
                        && self.selected.as_deref().is_some_and(|sel| {
                            sel == asid || self.session_tree_root_id(sel) == asid
                        });
                    if matches_selected {
                        self.descendants = sessions.clone();
                    }
                    let matching_tiles: Vec<usize> = self
                        .tiles
                        .iter()
                        .enumerate()
                        .filter(|(i, tile)| {
                            self.tile_computer(*i) == computer
                                && (*i != self.focus || !matches_selected)
                                && tile.asid.as_deref().is_some_and(|tid| {
                                    tid == asid || self.session_tree_root_id(tid) == asid
                                })
                        })
                        .map(|(i, _)| i)
                        .collect();
                    for idx in matching_tiles {
                        self.tiles[idx].slot.descendants = sessions.clone();
                    }
                }
            }
            Update::SavedPermissions { asid, items } => {
                if self.session_open_on_computer(&computer, &asid) {
                    if self.selected.as_deref() == Some(asid.as_str())
                        && self.active_session_computer() == computer
                    {
                        self.saved_permissions = items;
                    } else if let Some(slot) = self.parked_slot_on(&computer, &asid) {
                        slot.saved_permissions = items;
                    }
                }
            }
            Update::VcsOverviewLoaded { ref asid, .. }
            | Update::VcsCommitsLoaded { ref asid, .. }
            | Update::VcsPrsLoaded { ref asid, .. }
            | Update::VcsActionResult { ref asid, .. } => {
                if self.session_open_on_computer(&computer, asid) {
                    self.apply_updates(vec![update]);
                }
            }
            Update::Composer(composer) => self.on_composer_on(&computer, *composer),
            Update::OrchestrationFeed { live, .. } => {
                orchestration::note_gateway_feed(self, &computer, live)
            }
            Update::OrchestrationBots { change, .. } => {
                orchestration::bots::on_frame(self, &computer, &change)
            }
            Update::MediaReady => {
                if self.has_any_open_session_on(&computer) {
                    for tl in self.timelines.values_mut() {
                        tl.rev += 1;
                    }
                }
            }
            Update::RemoteFileLoaded {
                computer: file_comp,
                path,
                result,
            } => self.remote_file_loaded(&file_comp, &path, result),
            Update::Error(mut err)
                if !err.unreachable && self.has_any_open_session_on(&computer) =>
            {
                self.compacting_sessions.clear();
                err.message = crate::model::inbox::clean_error_message(&err.message);
                self.status = err.message.clone();
                self.error_at = Some(std::time::Instant::now());
                self.error = Some(err);
                HAS_TOASTS.store(true, Ordering::Release);
            }
            _ => {}
        }
    }

    fn on_action(&mut self, action: UiAction) {
        match action {
            UiAction::Open(asid) => self.open_session(&asid),
            UiAction::Toast { title, detail } => self.toast(title, detail),
            UiAction::ComputerUnpaired {
                computer,
                request,
                result,
            } => self.finish_computer_unpair(computer, request, result),
            UiAction::LocalPairingRevoked { id, result } => self.finish_local_revoke(id, result),
            UiAction::LocalInvite(id, result) => self.receive_local_invite(id, result),
            UiAction::DesktopRestartCheckpoint(saved) => self.restart_checkpoint_completed(saved),
            UiAction::CheckDesktopUpdateIfIdle => {
                if !matches!(
                    self.desktop_update,
                    crate::platform::update::Status::InstallFailed(_)
                ) {
                    self.check_desktop_update();
                }
            }
            UiAction::DesktopUpdate(status) => self.receive_desktop_update(status),
            UiAction::LocalPairings(devices) => {
                self.local_revoke.cancel_confirmation();
                self.local_pairings = devices;
            }
            UiAction::LocalGatewayControl(result) => self.receive_local_gateway_control(result),
            UiAction::LocalGatewayControlApplied(result) => {
                self.finish_local_gateway_action(result)
            }
            UiAction::LocalGatewayStatus(status) => self.receive_gateway_setup(status),
            UiAction::LocalGatewayReady => {
                crate::plugin::mcp_capability::schedule_reconcile(
                    &self.plugins,
                    &self.cfg.plugins_disabled,
                );
                // Never displace a remote computer, open session, terminal or
                // pending/unfinished work when background setup completes.
                if self.can_connect_new_local_gateway() {
                    self.switch_computer("local".into());
                }
            }
            UiAction::ToggleDiffPanel => self.toggle_diff_view(),
            UiAction::OpenDiffFile { asid, path } => {
                if self.selected.as_deref() == Some(asid.as_str())
                    && self.plugins.is_active("diff", &self.cfg.plugins_disabled)
                {
                    self.set_show_diff(true);
                    if let Some(diff) = &self.diff {
                        if let Some(idx) = diff.file_index(&path) {
                            self.diff_active_file = idx;
                        }
                    }
                    self.status = path;
                }
            }
            UiAction::ProjectPicked(path) => {
                if self.current_computer() == "local" {
                    home::pick_folder_path(self, path.display().to_string());
                }
            }
            UiAction::SessionMovePicked { asid, directory } => {
                self.send(Command::MoveSession {
                    asid: AgentSessionId(asid.clone()),
                    directory: directory.display().to_string(),
                });
            }
            UiAction::FoldersDropped(paths) => {
                let mut text = self.draft.text.clone();
                for path in paths {
                    if !text.is_empty() && !text.ends_with(' ') {
                        text.push(' ');
                    }
                    text.push_str(&path.display().to_string());
                }
                self.draft = TextEdit::new(text);
            }
            UiAction::ImagePasted(png) => {
                let token = self.next_token;
                composer::stage_png(self, png);
                composer::insert_staged_image_pill(self, token);
            }
            UiAction::FilesPicked(paths) => {
                composer::attach_dropped_files(self, &paths);
            }
            UiAction::PluginFilePicked(path) => {
                self.plugin_source = TextEdit::new(path.to_string_lossy().as_ref())
            }
            UiAction::ThemeFilePicked(path) => self.send(Command::ThemeImportFile(path)),
            UiAction::ViewerLoaded { path, loaded } => self.viewer_loaded(&path, *loaded),
            UiAction::FileSaved(result) => self.file_saved(result),
            UiAction::VoiceKey(store) => self.voice_form.key_saved = store,
            UiAction::UserConfigReloaded {
                config,
                broken,
                recovered,
                toast_error,
                manual,
            } => self.receive_user_config_reload(
                config.map(|c| *c),
                broken,
                recovered,
                toast_error,
                manual,
            ),
            UiAction::ExternalPluginsChanged => {
                self.hot_reload_external_plugins();
            }
            UiAction::SubmitComposer => composer::submit_session(self),
            UiAction::ComposerEdited
            | UiAction::ComposerKey { .. }
            | UiAction::QaStep(_)
            | UiAction::DropHover(_)
            | UiAction::PluginAsyncReady => {}
        }
    }

    pub fn hot_reload_external_plugins(&mut self) {
        let (added, updated, removed) = self.plugins.refresh_external_plugins();
        for gone in &removed {
            if self.active_plugin_page.as_deref() == Some(gone.as_str()) {
                self.active_plugin_page = None;
            }
            if self.active_plugin_drawer.as_deref() == Some(gone.as_str()) {
                self.active_plugin_drawer = None;
            }
            if self.active_plugin_modal.as_deref() == Some(gone.as_str()) {
                self.active_plugin_modal = None;
            }
            self.dock_tabs.retain(|t| t != gone);
        }
        let lang = self.cfg.general.language;
        if !added.is_empty() {
            self.notify(
                ToastLevel::Success,
                copy::tr(lang, "Loaded plugin"),
                Some(added.join(", ")),
            );
        } else if !updated.is_empty() {
            self.notify(
                ToastLevel::Info,
                copy::tr(lang, "Reloaded plugin"),
                Some(updated.join(", ")),
            );
        }
        crate::plugin::mcp_capability::schedule_reconcile(
            &self.plugins,
            &self.cfg.plugins_disabled,
        );
    }

    fn on_composer(&mut self, update: ComposerUpdate) {
        let computer = self.current_computer().to_string();
        self.on_composer_on(&computer, update);
    }

    fn on_composer_on(&mut self, computer: &str, update: ComposerUpdate) {
        let computer = crate::config::normalize_active_computer(computer);
        let is_current_computer = computer == self.current_computer();
        match update {
            ComposerUpdate::Files { generation, hits } => {
                if generation == self.file_search_generation
                    && (is_current_computer || self.active_session_computer() == computer)
                {
                    self.file_hits = hits;
                }
            }
            ComposerUpdate::SessionCatalogChanged(asid) => {
                if is_current_computer || self.session_open_on_computer(&computer, &asid.0) {
                    if let Some(info) = self
                        .session_on_computer(&computer, &asid.0)
                        .or_else(|| self.session_by_id(&asid.0))
                        .cloned()
                    {
                        self.request_session_catalog(&info);
                    }
                }
            }
            ComposerUpdate::ModelSwitchDeferred { asid, model } => {
                let key = (computer.clone(), asid.0.clone());
                self.staged_session_models
                    .insert(key.clone(), model.clone());
                self.deferred_model_switches.insert(key, model);
                if let Some(status) = self
                    .session_on_computer(&computer, &asid.0)
                    .map(|s| s.status)
                {
                    self.flush_deferred_model_switch(&computer, &asid.0, status);
                }
            }
            ComposerUpdate::ModelSwitchFailed(asid) => {
                let key = (computer, asid.0);
                self.staged_session_models.remove(&key);
                self.deferred_model_switches.remove(&key);
            }
            ComposerUpdate::Catalog {
                request,
                asid,
                agent,
                directory,
                view,
            } => {
                if let Some(asid) = asid {
                    if !is_current_computer && !self.session_open_on_computer(&computer, &asid.0) {
                        return;
                    }
                    let Some(view) = view else { return };
                    let focused_matches = self.selected.as_deref() == Some(asid.0.as_str())
                        && self.active_session_computer() == computer;
                    if focused_matches {
                        if self.catalog_request == request {
                            self.catalog = Some(view);
                        }
                    } else if let Some(tile_idx) = self.tile_of_on(&computer, &asid.0) {
                        if self.tiles[tile_idx].slot.catalog_request == request {
                            self.tiles[tile_idx].slot.catalog = Some(view);
                        }
                    } else if is_current_computer {
                        if let Some(tile) = self
                            .tiles
                            .iter_mut()
                            .find(|t| t.asid.as_deref() == Some(asid.0.as_str()))
                        {
                            if tile.slot.catalog_request == request {
                                tile.slot.catalog = Some(view);
                            }
                        }
                    }
                    return;
                }
                if !is_current_computer {
                    return;
                }
                if let Some(ref view_arc) = view {
                    orchestration::on_catalog(self, request, &agent, view_arc.clone());
                }
                let typed = self.start_cwd.text.trim();
                let start = agent == self.start_agent
                    && directory.as_deref().unwrap_or("").trim_end_matches('/')
                        == typed.trim_end_matches('/');
                if start && self.start_catalog_request == request {
                    self.start_catalog_request = 0;
                    self.start_catalog_failed = view.is_none();
                    if let Some(view) = view {
                        self.start_catalog = Some(view);
                    }
                }
            }
            ComposerUpdate::Staged { id, result } => composer::finish_staging(self, id, result),
            ComposerUpdate::Submitted { token, ok } => {
                let detail = self
                    .pending_submit_detail
                    .as_ref()
                    .is_some_and(|(t, _, _)| *t == token)
                    .then(|| self.pending_submit_detail.take())
                    .flatten();
                if !ok
                    && self
                        .pending_start
                        .as_ref()
                        .is_some_and(|(_, pending_tok)| *pending_tok == token)
                {
                    self.cleanup_pending_start();
                }
                // Read before `echo_submitted`, which clears it.
                let pending = self.pending_submit;
                // An echoed prompt left the draft when it was sent; its
                // bubble says how the send went.
                if self.echo_submitted(token, ok) {
                    self.status = if ok { "Sent" } else { "Send failed" }.into();
                    return;
                }
                let Some((pending, slot)) = pending else {
                    return;
                };
                if pending != token {
                    return;
                }
                if ok {
                    let submitted = detail.as_ref().map(|(_, text, _)| text.as_str());
                    let should_clear = |draft: &TextEdit| {
                        submitted.is_none_or(|sent| draft.text.trim() == sent.trim())
                    };
                    match slot {
                        Slot::Session => {
                            if should_clear(&self.draft) {
                                self.draft = composer::fresh("");
                                self.mention_file_tokens.clear();
                                self.persist_draft(slot);
                            }
                            self.staged.clear();
                        }
                        Slot::Start => {
                            if should_clear(&self.start_draft) {
                                self.start_draft = composer::fresh("");
                                self.mention_file_tokens.clear();
                                self.persist_draft(slot);
                            }
                            self.start_staged.clear();
                        }
                    }
                    if let Some((_, _, Some(args))) = detail {
                        composer::toast_skill_args(self, &args);
                    }
                    self.status = "Sent".into();
                } else {
                    self.status = "Send failed".into();
                }
            }
            ComposerUpdate::HandedOff {
                token,
                source_asid: _,
                result,
            } => match result {
                Ok(receipt) => {
                    self.drop_handoff_echo(token);
                    let target_asid = receipt.target_asid.clone();
                    self.merge_sessions_on(&computer, vec![receipt.target_session]);
                    if is_current_computer {
                        self.open_session_current(&target_asid);
                    }
                    self.status = "Handed off".into();
                }
                Err(reason) => {
                    self.echo_submitted(token, false);
                    self.status = "Send failed".into();
                    self.toast_error(
                        copy::tr_ref(self.cfg.general.language, "Handoff failed"),
                        Some(reason),
                    );
                }
            },
            ComposerUpdate::Branch { cwd, info } => {
                if is_current_computer || self.has_any_open_session_on(&computer) {
                    self.branches.insert(cwd, info);
                }
            }
            ComposerUpdate::Peers { peers } => {
                if !is_current_computer {
                    return;
                }
                let curr = self.current_computer().to_string();
                if Self::is_remote_computer_id(&curr) {
                    // A remote gateway reports *itself* as `"self"` and lists its
                    // own perspective of peers. Never let that overwrite this
                    // machine's local identity or replace the local peer list.
                    if let Some(remote_self) = peers
                        .iter()
                        .find(|p| matches!(p.server_id.as_str(), "self" | "local"))
                    {
                        // Without a `machine_id` its `/api/meta` did not answer and the
                        // name is only its host: keep the name saved at pairing.
                        let named =
                            remote_self.machine_id.is_some() && !remote_self.name.trim().is_empty();
                        if named {
                            self.cfg.computers.entry(curr.clone()).or_default().name =
                                remote_self.name.clone();
                        }
                        if let Some(existing) = self.peers.iter_mut().find(|p| p.server_id == curr)
                        {
                            existing.reachable = remote_self.reachable;
                            if named {
                                existing.name = remote_self.name.clone();
                            }
                        }
                    }
                } else {
                    if let Some(local_self) = peers
                        .iter()
                        .find(|p| matches!(p.server_id.as_str(), "self" | "local"))
                        .filter(|p| !p.name.trim().is_empty())
                    {
                        self.local_computer_name = Some(local_self.name.clone());
                    }
                    for p in &peers {
                        if p.server_id != "self" && p.server_id != "local" {
                            let entry = self.cfg.computers.entry(p.server_id.clone()).or_default();
                            if !p.name.is_empty() {
                                entry.name = p.name.clone();
                            }
                            if entry.token.is_none() {
                                if let Some(url) = &p.url {
                                    entry.url = Some(url.clone());
                                }
                            }
                        }
                    }
                    self.peers = peers;
                }
            }
            ComposerUpdate::AutoApprove { asid, enabled } => {
                if is_current_computer || self.session_open_on_computer(&computer, &asid) {
                    if let Some(on) = enabled {
                        self.auto_approve.insert(asid, on);
                    }
                }
            }
        }
    }
}

// ---- shared view helpers ------------------------------------------------------------

fn local_host_name() -> Option<String> {
    if cfg!(test) {
        return None;
    }
    static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOST.get_or_init(|| {
        if let Ok(value) = std::env::var("HOSTNAME") {
            let trimmed = value.trim().trim_end_matches(".local").trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        let output = std::process::Command::new("hostname").output().ok()?;
        let name = String::from_utf8(output.stdout).ok()?;
        let trimmed = name.trim().trim_end_matches(".local").trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
    .clone()
}

pub fn muted(k: &Kit, s: impl Into<String>) -> El {
    rune::text(s.into())
        .font(k.ty.small)
        .color(k.c.text_muted)
        .wrap()
}

/// A page that owns the whole card, with no toolbar over it (Inbox, Tasks):
/// the stage rises under the card's empty toolbar row so its panes start at
/// the card's top edge.
pub fn card_stage(key: &str, panes: El) -> El {
    let lift = rune_kit::shell::TOOLBAR_HEIGHT;
    let mut stage = rune::col().key(format!("{key}-stage")).w_full();
    // As tall as the whole card (not shrunk to the room under the row).
    stage = match rune::memo::layout_with("main-pane", |r| r[3]) {
        Some(h) => stage.h(h).min_h(h).offset(0.0, -lift),
        None => stage.h_full(),
    };
    // The shell sizes a page to the room under the toolbar row; the stage
    // inside keeps its own height past that.
    rune::col()
        .key(format!("{key}-page"))
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(stage.child(panes.w_full().h_full().min_h(0.0)))
}

pub fn title_of(info: &AgentSessionInfo) -> String {
    let mut raw = info.title.as_str();
    for marker in [
        "\n\nShepherd Lead mode — ",
        "\n\nLead Advisor mode — ",
        "\n\nAvailable agents in your pool:",
        "\n\nYou were started for a Muqun task:",
        "\n\nMuqun computer references",
    ] {
        if let Some((head, _)) = raw.split_once(marker) {
            raw = head;
        }
    }
    let first_line = raw
        .lines()
        .map(|line| line.trim().trim_start_matches('#').trim())
        .find(|line| {
            !line.is_empty()
                && !line.starts_with("Shepherd Lead mode — ")
                && !line.starts_with("Lead Advisor mode — ")
        });
    if let Some(clean) = first_line {
        if clean.starts_with("You are the designated **Read-Only Senior Code Reviewer**") {
            return "Shepherd Code Review".to_string();
        }
        if clean.starts_with("You are a **Read-Only Senior Technical Advisor**") {
            return "Shepherd Advisor".to_string();
        }
        let collapsed: String = clean.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            if collapsed.chars().count() > 88 {
                let mut truncated: String = collapsed.chars().take(87).collect();
                truncated.push('…');
                return truncated;
            }
            return collapsed;
        }
    }
    let fallback: String = info.asid.0.split_whitespace().collect::<Vec<_>>().join(" ");
    if fallback.is_empty() {
        agents::name(&info.agent_id, &[])
    } else {
        fallback
    }
}

/// What a session is doing, as the shell shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Working,
    NeedsYou,
    Failed,
    Idle,
}

impl UiState {
    /// The appearance actually in force: the system value Rune reported when
    /// the scheme follows it (`Scheme::System`), else the configured one.
    /// `dark` alone is the configured preference, not the system appearance.
    pub fn effective_dark(&self) -> bool {
        let sys = self
            .omarchy_dark
            .get()
            .or_else(|| self.system_dark.get())
            .unwrap_or(self.dark);
        self.is_dark(sys)
    }

    pub fn look(&self) -> Look {
        Look::of(&self.cfg.appearance, self.effective_dark())
    }

    pub fn scheme(&self) -> ColorScheme {
        if self.effective_dark() {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        }
    }

    /// Active Home 2.5D pointer parallax strength (`0.0..=1.0`), or `0.0` outside
    /// Home or when theme effects / motion are disabled.
    pub fn home_parallax_factor(&self) -> f32 {
        if self.mode != Mode::Home || !self.look().effects {
            return 0.0;
        }
        crate::theme::apply::desktop()
            .and_then(|d| d.parallax)
            .unwrap_or(0.35)
            .clamp(0.0, 1.0)
    }

    /// Pointer-driven `[dx, dy]` shift for a Home depth layer.
    pub fn home_parallax_offset(&self, depth_x: f32, depth_y: f32) -> [f32; 2] {
        let factor = self.home_parallax_factor();
        if factor <= 0.0 {
            return [0.0, 0.0];
        }
        [
            self.home_pointer[0] * factor * depth_x,
            self.home_pointer[1] * factor * depth_y,
        ]
    }

    /// Whether a session has a permission or form waiting on the owner.
    pub fn session_waiting(&self, asid: &str) -> bool {
        self.waiting_perms.get(asid).is_some_and(|p| !p.is_empty())
            || self.waiting_forms.get(asid).is_some_and(|f| !f.is_empty())
    }

    pub fn activity(&self, info: &AgentSessionInfo) -> Activity {
        if self.session_waiting(&info.asid.0) {
            Activity::NeedsYou
        } else {
            match info.status {
                AgentSessionStatus::Busy | AgentSessionStatus::Retry => Activity::Working,
                AgentSessionStatus::Failed => Activity::Failed,
                _ => Activity::Idle,
            }
        }
    }

    /// The selected text of the focused field, when it has a selection.
    fn focused_selection(&self) -> Option<String> {
        [
            &self.draft,
            &self.start_draft,
            &self.search,
            &self.folder_query,
            &self.git_branch_query,
            &self.model_query,
            &self.task_goal,
            &self.theme_url,
            &self.plugin_source,
            &self.plugin_query,
            &self.theme_query,
            &self.cwd_input,
            &self.rename_edit,
            &self.project_edit,
            &self.quick_notes_edit,
            &self.browser.address,
            &self.pairing_url_input,
            &self.pairing_code_input,
        ]
        .into_iter()
        .chain(self.form_inputs.values())
        .chain(
            self.plugin_fields
                .values()
                .flat_map(|fields| fields.values()),
        )
        .chain(self.agent_inputs.values())
        .find(|e| e.focused)
        .map(|e| e.selected().to_string())
        .filter(|t| !t.is_empty())
    }

    /// Start the clock of every session that began working, stop the rest.
    fn note_busy(&mut self) {
        let now = now_ms();
        let mut working: HashSet<String> = self
            .sessions
            .iter()
            .filter(|i| {
                matches!(
                    i.status,
                    AgentSessionStatus::Busy | AgentSessionStatus::Retry
                )
            })
            .map(|i| i.asid.0.clone())
            .collect();
        for (idx, tile) in self.tiles.iter().enumerate() {
            if let Some(asid) = tile.asid.as_deref() {
                let comp = self.tile_computer(idx);
                if self.session_on_computer(&comp, asid).is_some_and(|i| {
                    matches!(
                        i.status,
                        AgentSessionStatus::Busy | AgentSessionStatus::Retry
                    )
                }) {
                    working.insert(asid.to_owned());
                }
            }
        }
        self.busy_since.retain(|asid, _| working.contains(asid));
        for asid in working {
            self.busy_since.entry(asid).or_insert(now);
        }
    }

    /// The folder's short name for a session (`gateway` for `/home/me/gateway`).
    pub fn folder_name(info: &AgentSessionInfo) -> Option<String> {
        let dir = info.directory.as_deref()?.trim_end_matches('/');
        let name = dir.rsplit('/').next().unwrap_or(dir);
        (!name.is_empty()).then(|| name.to_string())
    }

    /// The checkout's branch for a session's folder, when the core resolved it.
    pub fn branch_of(&self, info: &AgentSessionInfo) -> Option<String> {
        let dir = info.directory.as_deref()?;
        self.directories.get(dir).and_then(|d| d.branch.clone())
    }
}

/// Milliseconds since the epoch, now.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// `updated_ms` as a short relative time ("now", "4m", "3h", "2d").
pub fn ago(updated_ms: u64, now: u64, language: crate::config::Language) -> String {
    if updated_ms == 0 {
        return String::new();
    }
    let secs = now.saturating_sub(updated_ms) / 1000;
    match secs {
        0..=59 => tr(language, "now"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// A small status pill: a dot (or spinner) and a word, in the state's colour.
/// How much room a column has, read from its last layout: chrome drops
/// its secondary pieces as a right-hand panel squeezes the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fit {
    /// Under ~400 pt: one thing per line, icons for words.
    Tight,
    /// Under ~640 pt: secondary pieces fold away.
    Narrow,
    Wide,
}

impl Fit {
    pub fn of_width(width: f32) -> Fit {
        if width < 400.0 {
            Fit::Tight
        } else if width < 640.0 {
            Fit::Narrow
        } else {
            Fit::Wide
        }
    }

    /// The fit of the element keyed `key`, as it was last laid out (wide
    /// before its first layout).
    pub fn of(key: &str) -> Fit {
        rune::memo::layout_with(key, |r| Fit::of_width(r[2])).unwrap_or(Fit::Wide)
    }
}

pub fn activity_pill(
    k: &Kit,
    look: &Look,
    activity: Activity,
    language: crate::config::Language,
) -> El {
    activity_mark(k, look, activity, language, true)
}

/// The activity pill, or with `word` false only its mark (a narrow
/// header), the word kept as its label and tooltip.
pub fn activity_mark(
    k: &Kit,
    look: &Look,
    activity: Activity,
    language: crate::config::Language,
    word_shown: bool,
) -> El {
    let (color, word) = match activity {
        Activity::Working => (k.c.text_accent, tr(language, "Working")),
        Activity::NeedsYou => (k.c.warning.icon, tr(language, "Needs you")),
        Activity::Failed => (k.c.danger.icon, tr(language, "Failed")),
        Activity::Idle => (k.c.text_faint, tr(language, "Idle")),
    };
    let mark = match activity {
        Activity::Working => crate::ui::art::ActivityMark::Compact.build(k),
        Activity::NeedsYou => look.pulse(rune::el().size(7.0, 7.0).radius(3.5).fill(color)),
        _ => rune::el().size(7.0, 7.0).radius(3.5).fill(color),
    };
    let pill = rune::row()
        .key("activity")
        .h(20.0)
        .px(8.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.lg)
        .fill(color.alpha(if activity == Activity::Idle {
            0.08
        } else {
            0.14
        }))
        .role("status")
        .label(word.clone())
        .help(word.clone())
        .child(mark.a11y_hidden());
    if !word_shown {
        return pill.px(6.0);
    }
    pill.child(
        rune::text(word)
            .font(k.ty.small_medium)
            .color(color)
            .a11y_hidden(),
    )
}

use copy::tr;

pub fn on_key(s: &mut UiState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.gateway_setup.is_some() {
        return false;
    }
    if keymap::dispatch(s, ev, tx) {
        return true;
    }
    // Shift+Insert pastes and Ctrl+Insert copies in every field, as Ctrl+V
    // and Ctrl+C do: dictation and clipboard tools paste with Shift+Insert.
    if ev.key == rune::Key::Insert && !ev.mods.alt {
        if ev.mods.shift && !ev.mods.ctrl {
            tx.request_paste();
            return true;
        }
        if ev.mods.ctrl && !ev.mods.shift {
            if let Some(text) = s.focused_selection() {
                tx.copy(text);
                return true;
            }
        }
    }
    false
}

pub fn view(s: &UiState, cx: &mut Cx<UiState>) -> El {
    keymap::sync_active_keymap(&s.cfg.keymap);
    // Desktop CI smoke greps this once the first frame builds (xvfb / lavapipe).
    static FIRST_FRAME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    if FIRST_FRAME.swap(false, std::sync::atomic::Ordering::Relaxed) {
        tracing::debug!("build_ui");
    }
    let portal_dark = cx.system_dark();
    if s.system_dark.get() != Some(portal_dark) {
        s.system_dark.set(Some(portal_dark));
        s.omarchy_dark.set(None);
    }
    let system_dark = s.omarchy_dark.get().unwrap_or(portal_dark);
    s.system_reduced_motion.set(cx.is_reduced_motion());
    let dark = s.is_dark(system_dark);
    let scheme = if dark {
        ColorScheme::Dark
    } else {
        ColorScheme::Light
    };
    let mut k =
        crate::theme::apply::palette(scheme).map_or_else(|| Kit::neutral(dark), |p| p.kit());
    let look = s.look();
    crate::theme::look::tune_kit(&mut k, &s.cfg.appearance);
    crate::theme::look::tune_kit_for_look(&mut k, &s.cfg.appearance, &look);
    let [ring, _, _] = crate::theme::look::highlight_colors_for(&k, dark);
    cx.focus_ring(2.0, 1.5, ring.alpha(0.65));
    if s.cfg.appearance.reduced_motion {
        cx.reduced_motion(true);
    }
    let mut layer: Vec<El> = Vec::new();
    if s.gateway_setup.is_some() {
        gateway_setup::mount(s, &k, &mut layer);
        let background = rune::el().w_full().h_full().linear_gradient(
            0.8,
            [
                (0.0, k.c.bg_base),
                (0.55, k.c.bg_base.mix(k.c.icon_accent, 0.035)),
                (1.0, k.c.bg_base),
            ],
        );
        return rune_kit::root(background, layer);
    }
    let mut body = shell::view(s, cx, &k, &mut layer);
    look.stylize_tree(&k, &mut body);
    viewer::image_overlay(s, &k, cx.env().scale, &mut layer);
    if let Some(selection) = s.row_menu.as_ref().and_then(|m| m.selection.as_ref()) {
        cx.mark_texts(
            selection
                .texts()
                .iter()
                .filter(|t| t.is_selected())
                .map(rune::SelectedText::mark),
        );
    }
    parts::pane::row_menu(s, &k, &mut layer);
    welcome::mount(s, &k, &mut layer);
    if let (Some(splash), Some(images)) = (s.splash.as_ref(), s.images.as_ref()) {
        if let Some(stage) = splash.view(images, &k, &s.look(), scheme) {
            layer.push(stage);
        }
    }
    palette::mount(s, &k, &mut layer);
    crate::plugin::window::mount_modal(s, &k, cx.env().scale, &mut layer);
    shortcuts::mount(s, &k, &mut layer);
    pair_computer::mount(s, &k, &mut layer);
    desktop_update::mount(s, &k, &mut layer);
    if s.error.is_some() || !s.toasts.is_empty() || s.file_lookup.is_some() {
        layer.push(notifications::region(s, &k));
    }
    rune_kit::root(body, layer).on_paste_content(|s: &mut UiState, content, tx| {
        composer::take_window_paste(s, content, tx)
    })
}

/// Park on the inbox condition variable and push coalesced batches into Rune state.
pub fn spawn_inbox_pump(inbox: Arc<Inbox>, handle: rune::AppHandle<UiState>) {
    let queued = Arc::new(AtomicBool::new(false));
    std::thread::Builder::new()
        .name("muqun-ui-inbox".into())
        .spawn(move || {
            let mut seen = 0u64;
            loop {
                if !queued.swap(true, Ordering::SeqCst) {
                    let inbox_ref = inbox.clone();
                    let queued_ref = queued.clone();
                    handle.update_if(move |s, tx| {
                        queued_ref.store(false, Ordering::SeqCst);
                        let batch = inbox_ref.take();
                        let mut changed = false;
                        if !batch.is_empty() {
                            let questions = |s: &UiState| -> Vec<String> {
                                s.selected
                                    .as_deref()
                                    .map(|asid| {
                                        parts::question::pending_forms(s, asid)
                                            .into_iter()
                                            .map(|form| form.id.clone())
                                            .collect()
                                    })
                                    .unwrap_or_default()
                            };
                            let before = questions(s);
                            let previous = s.gateway_setup.clone();
                            let prev_update_panel = s.desktop_update_panel;
                            let prev_update_status = s.desktop_update.clone();
                            s.apply_updates(batch);
                            if !s.cfg.appearance.reduced_motion
                                && !s.system_reduced_motion.get()
                                && (before != questions(s)
                                    || previous != s.gateway_setup
                                    || prev_update_panel != s.desktop_update_panel
                                    || prev_update_status != s.desktop_update)
                            {
                                tx.animated();
                            }
                            changed = true;
                        }
                        if LAYOUT_DIRTY.swap(false, Ordering::AcqRel) {
                            s.persist_layout();
                        }
                        changed |= s.poll_toasts(tx);
                        changed
                    });
                }
                inbox.wait(&mut seen);
            }
        })
        .expect("inbox pump");
}

#[cfg(test)]
mod tests {
    #[test]
    fn refreshing_sessions_clears_old_suggestions_without_crossing_computers() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        let mut old = session_fixture("same");
        old.prompt_suggestion = Some("Old suggestion".into());
        s.merge_sessions_on("local", vec![old.clone()]);
        s.merge_sessions_on("mini", vec![old]);
        s.merge_sessions_on("local", vec![session_fixture("same")]);
        assert_eq!(s.sessions[0].prompt_suggestion, None);
        assert_eq!(
            s.computer_data["mini"].sessions[0]
                .prompt_suggestion
                .as_deref(),
            Some("Old suggestion")
        );
    }

    fn session_fixture(id: &str) -> AgentSessionInfo {
        serde_json::from_value(serde_json::json!({
            "asid": id, "agent_id": "codex", "title": id,
            "status": "idle", "directory": "/project", "updated_ms": 1
        }))
        .unwrap()
    }

    #[test]
    fn remote_attention_routes_to_its_owner_without_leaking_local_forms_or_answers() {
        use crate::model::fleet_attention::{notice_key, Change, Pending};
        use crate::model::notify::{Attention, AttentionKind};
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        s.cfg.notifications.enabled = false;
        s.sessions = vec![session_fixture("same")];
        s.waiting_forms.insert(
            "same".into(),
            vec![serde_json::from_value(serde_json::json!({
                "id":"question", "asid":"same", "title":"local", "fields":[]
            }))
            .unwrap()],
        );
        s.form_inputs.insert(
            "question/answer".into(),
            TextEdit::new("local private draft"),
        );
        let pending = Pending {
            computer: "mini".into(),
            asid: "same".into(),
            request: "f:question".into(),
            kind: AttentionKind::Question,
            title: "remote".into(),
        };
        s.apply_updates(vec![Update::FleetAttention(Box::new(Change {
            computer: "mini".into(),
            pending: vec![pending.clone()],
            raised: vec![Attention {
                asid: "same".into(),
                kind: AttentionKind::Question,
            }],
            info: HashMap::new(),
        }))]);
        assert_eq!(s.waiting_count(), 2);
        assert_eq!(inbox::items(&s).len(), 2);
        assert!(
            s.toasts.is_empty(),
            "disabled notifications leave the inbox available without interrupting"
        );
        s.open_notification(&notice_key("mini", "same"));
        assert_eq!(s.current_computer(), "mini");
        assert_eq!(s.selected.as_deref(), Some("same"));
        assert!(s.waiting_forms.is_empty());
        assert!(s.form_inputs.is_empty());
        assert_eq!(
            s.waiting_count(),
            1,
            "the pending summary remains visible until the full form loads"
        );
        s.apply_updates(vec![Update::FleetAttention(Box::new(Change {
            computer: "mini".into(),
            pending: vec![],
            raised: vec![],
            info: HashMap::new(),
        }))]);
        assert_eq!(s.waiting_count(), 0);
        s.switch_computer("local".into());
        assert_eq!(s.form_inputs["question/answer"].text, "local private draft");
    }

    #[test]
    fn message_fork_requires_explicit_cutoff_support_for_that_sessions_agent() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        crate::ui::test_state::split(&mut s);
        let asid = s.selected.clone().unwrap();
        let agent_id = s.session_by_id(&asid).unwrap().agent_id.clone();
        let index = s
            .agents
            .iter()
            .position(|agent| agent.id == agent_id)
            .unwrap();
        s.agents[index]
            .features
            .extra
            .remove("sessionForkFromMessage");
        s.agents[index]
            .features
            .extra
            .insert("sessionFork".into(), serde_json::json!(true));
        assert!(
            !s.can_fork_from_message(&asid),
            "whole-session support is insufficient"
        );
        s.agents[index]
            .features
            .extra
            .insert("sessionForkFromMessage".into(), serde_json::json!(true));
        assert!(s.can_fork_from_message(&asid));
        assert!(!s.can_fork_from_message("missing-session"));
        s.agents[index]
            .features
            .extra
            .insert("sessionFork".into(), serde_json::json!(false));
        assert!(!s.can_fork_from_message(&asid));

        s.agents[index].features.extra.remove("sessionMove");
        assert!(
            !s.can_move_session("local", &asid),
            "missing sessionMove fails closed"
        );
        s.agents[index]
            .features
            .extra
            .insert("sessionMove".into(), serde_json::json!(true));
        assert!(s.can_move_session("local", &asid));
        s.agents[index]
            .features
            .extra
            .insert("sessionMove".into(), serde_json::json!(false));
        assert!(!s.can_move_session("local", &asid));
    }

    #[test]
    fn event_only_question_is_available_and_clears_after_remote_answer() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let request: FormRequest = serde_json::from_value(serde_json::json!({
            "id":"question", "asid":"session", "title":"Question", "nonblocking":true,
            "fields":[{"type":"string", "key":"answer", "title":"Answer", "required":true}]
        }))
        .unwrap();
        s.apply_updates(vec![Update::event(AgentDomainEvent::FormPending {
            asid: AgentSessionId("session".into()),
            request,
            seq: 1,
        })]);
        assert_eq!(parts::question::pending_forms(&s, "session").len(), 1);
        let mut next = s.waiting_forms["session"][0].clone();
        next.id = "next-question".into();
        s.apply_updates(vec![Update::event(AgentDomainEvent::FormPending {
            asid: AgentSessionId("session".into()),
            request: next,
            seq: 2,
        })]);
        s.form_inputs
            .insert("next-question/answer".into(), TextEdit::new("keep me"));
        assert_eq!(parts::question::pending_forms(&s, "session").len(), 2);
        assert!(parts::question::pending_forms(&s, "other").is_empty());
        s.form_inputs
            .insert("question/answer".into(), TextEdit::new("unfinished"));
        s.apply_updates(vec![Update::event(AgentDomainEvent::FormResolved {
            asid: AgentSessionId("session".into()),
            form_id: "question".into(),
            reason: None,
            seq: 3,
        })]);
        let remaining = parts::question::pending_forms(&s, "session");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "next-question");
        assert_eq!(s.form_inputs["next-question/answer"].text, "keep me");
        assert!(!s.form_inputs.contains_key("question/answer"));
    }

    #[test]
    fn delayed_catalog_returns_to_requesting_tile() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("focused".into());
        s.tiles = vec![Tile::session("focused"), Tile::session("parked")];
        let current = Arc::new(CatalogView {
            catalog: Default::default(),
        });
        let arriving = Arc::new(CatalogView {
            catalog: Default::default(),
        });
        s.catalog = Some(current.clone());
        s.tiles[1].slot.catalog_request = 2;
        s.on_composer(ComposerUpdate::Catalog {
            request: 2,
            asid: Some(AgentSessionId("parked".into())),
            agent: "codex".into(),
            directory: None,
            view: Some(arriving.clone()),
        });
        // A slower read started before the model switch completes afterwards.
        s.on_composer(ComposerUpdate::Catalog {
            request: 1,
            asid: Some(AgentSessionId("parked".into())),
            agent: "codex".into(),
            directory: None,
            view: Some(current.clone()),
        });
        assert!(Arc::ptr_eq(s.catalog.as_ref().unwrap(), &current));
        assert!(Arc::ptr_eq(
            s.tiles[1].slot.catalog.as_ref().unwrap(),
            &arriving
        ));
        s.focus_tile(1);
        assert!(Arc::ptr_eq(s.catalog.as_ref().unwrap(), &arriving));
    }

    #[test]
    fn aggregate_click_routes_before_open_and_restores_local_draft() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "self".into();
        s.sessions = vec![session_fixture("local-session")];
        s.open_session("local-session");
        s.draft = TextEdit::new("unfinished local draft");
        s.computer_data.insert(
            "mini".into(),
            ComputerData {
                sessions: vec![session_fixture("remote-session")],
                ..Default::default()
            },
        );
        s.switch_computer("all".into());
        while rx.try_recv().is_ok() {}
        s.open_session("remote-session");
        assert_eq!(s.current_computer(), "mini");
        let mut switched = false;
        let mut opened = false;
        while let Ok(command) = rx.try_recv() {
            match command {
                Command::SwitchComputer(computer) => {
                    assert_eq!(computer, "mini");
                    switched = true;
                }
                Command::OpenSession(asid) | Command::OpenTile(asid) => {
                    assert!(switched, "must select the owning hub before opening");
                    assert_eq!(asid.0, "remote-session");
                    opened = true;
                }
                _ => {}
            }
        }
        assert!(opened);
        s.switch_computer("all".into());
        s.open_session("local-session");
        assert_eq!(s.current_computer(), "local");
        assert_eq!(s.draft.text, "unfinished local draft");
        assert!(!s.computer_data.contains_key("all"));
        assert!(!s.computer_data.contains_key("self"));
    }

    #[test]
    fn background_computer_updates_do_not_cross_workspaces_and_delivery_settles_its_draft() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        s.sessions = vec![session_fixture("same-id")];
        s.open_session("same-id");
        s.draft = TextEdit::new("local submitted draft");
        let token = s.token(Slot::Session);
        s.switch_computer("mini".into());
        s.sessions = vec![session_fixture("same-id")];
        s.open_session("same-id");
        s.draft = TextEdit::new("remote unsent draft");
        s.apply_updates(vec![Update::Computer {
            computer: "local".into(),
            generation: 0,
            updates: vec![
                Update::SessionOpenFailed {
                    asid: "same-id".into(),
                    message: "old error".into(),
                },
                Update::Composer(Box::new(ComposerUpdate::Submitted { token, ok: true })),
            ],
        }]);
        assert!(s.session_open_errors.is_empty());
        assert_eq!(s.draft.text, "remote unsent draft");
        s.switch_computer("local".into());
        assert!(s.pending_submit.is_none());
        assert!(
            s.draft.text.is_empty(),
            "successful old delivery must settle the local draft"
        );
        s.switch_computer("mini".into());
        assert_eq!(s.draft.text, "remote unsent draft");
    }

    #[test]
    fn created_session_receipt_survives_leaving_its_computer() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        s.sessions = vec![session_fixture("new-42")];
        s.tiles = vec![Tile::session("new-42")];
        s.selected = Some("new-42".into());
        s.pending_start = Some(("new-42".into(), 42));
        s.pending_submit = Some((42, Slot::Start));
        s.start_draft = TextEdit::new("sent to local");
        s.switch_computer("mini".into());
        s.start_draft = TextEdit::new("keep remote draft");
        s.apply_updates(vec![Update::Computer {
            computer: "local".into(),
            generation: 0,
            updates: vec![
                Update::SessionCreated(Box::new(session_fixture("created-local")), Some(42)),
                Update::Composer(Box::new(ComposerUpdate::Submitted {
                    token: 42,
                    ok: true,
                })),
            ],
        }]);
        assert_eq!(s.start_draft.text, "keep remote draft");
        while rx.try_recv().is_ok() {}
        s.switch_computer("local".into());
        assert_eq!(s.selected.as_deref(), Some("created-local"));
        assert!(s.pending_start.is_none());
        assert!(s.pending_submit.is_none());
        assert!(s.sessions.iter().all(|session| session.asid.0 != "new-42"));
        assert!(s.start_draft.text.is_empty());
        let mut reopened = false;
        let mut switched = false;
        while let Ok(command) = rx.try_recv() {
            if matches!(&command, Command::SwitchComputer(computer) if computer == "local") {
                switched = true;
            }
            if let Command::OpenTile(asid) = command {
                assert!(
                    switched,
                    "receipt-triggered reads must follow the backend barrier"
                );
                assert_eq!(asid.0, "created-local");
                reopened = true;
            }
        }
        assert!(reopened);
        s.switch_computer("mini".into());
        assert_eq!(s.start_draft.text, "keep remote draft");
    }

    #[test]
    fn aggregate_lists_keep_origin_and_retry_reopens_an_existing_tile() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        s.sessions = vec![session_fixture("local-session")];
        s.switch_computer("all".into());
        s.apply_updates(vec![Update::Computer {
            computer: "mini".into(),
            generation: 4,
            updates: vec![Update::AgentSessions {
                agent: "codex".into(),
                sessions: vec![session_fixture("remote-session")],
            }],
        }]);
        assert_eq!(
            s.computer_of_session("remote-session").as_deref(),
            Some("mini")
        );
        assert_eq!(
            s.computer_of_session("local-session").as_deref(),
            Some("local")
        );
        s.open_session("remote-session");
        s.apply_updates(vec![Update::SessionOpenFailed {
            asid: "remote-session".into(),
            message: "failed".into(),
        }]);
        assert!(s.session_open_errors.contains_key("remote-session"));
        while rx.try_recv().is_ok() {}
        s.retry_open_session("remote-session");
        assert!(!s.session_open_errors.contains_key("remote-session"));
        assert!(matches!(rx.try_recv(), Ok(Command::OpenSession(id)) if id.0 == "remote-session"));
        s.apply_updates(vec![Update::Computer {
            computer: "mini".into(),
            generation: 3,
            updates: vec![Update::SessionOpenFailed {
                asid: "remote-session".into(),
                message: "stale failure".into(),
            }],
        }]);
        assert!(s.session_open_errors.is_empty());
    }

    #[test]
    fn restored_split_loads_every_session_without_focus_clicks() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = super::UiState::new(tx);
        s.tiles_restored = false;
        s.cfg.ui.tiles = vec!["session:left".into(), "session:right".into()];
        let saved_layout = crate::config::TileNode::Split {
            across: false,
            ratio: 0.31,
            a: Box::new(crate::config::TileNode::Leaf(1)),
            b: Box::new(crate::config::TileNode::Leaf(0)),
        };
        s.cfg.ui.tile_layout = Some(saved_layout.clone());
        s.sessions = ["left", "right"]
            .into_iter()
            .map(|id| {
                serde_json::from_value(serde_json::json!({
                    "asid": id, "agent_id": "codex", "title": id,
                    "status": "idle", "directory": "/project", "updated_ms": 1
                }))
                .unwrap()
            })
            .collect();
        s.restore_tiles();
        let mut opened = std::collections::HashSet::new();
        while let Ok(command) = rx.try_recv() {
            if let crate::model::commands::Command::OpenSession(id)
            | crate::model::commands::Command::OpenTile(id) = command
            {
                opened.insert(id.0);
            }
        }
        assert_eq!(
            opened,
            ["left".to_string(), "right".to_string()]
                .into_iter()
                .collect()
        );
        assert_eq!(s.selected.as_deref(), Some("left"));
        assert_eq!(s.tile_layout(), saved_layout);
        assert_eq!(s.cfg.ui.tile_layout, Some(saved_layout));
    }
    use super::*;

    #[test]
    fn toasts_expire_after_ttl() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut s = UiState::new(tx);
        s.toast("Notice", None);
        assert_eq!(s.toasts.len(), 1);
        assert!(HAS_TOASTS.load(Ordering::Acquire));

        // Not yet expired
        assert!(!s.expire_toasts());
        assert_eq!(s.toasts.len(), 1);

        // Move created_at into the past
        s.toasts[0].created_at = std::time::Instant::now() - std::time::Duration::from_millis(3600);
        assert!(s.expire_toasts());
        assert!(s.toasts.is_empty());
        assert!(!HAS_TOASTS.load(Ordering::Acquire));
    }

    #[test]
    fn on_agents_triggers_start_catalog_refresh_on_first_launch() {
        use crate::model::commands::Command;
        use crate::model::compose::ComposeCommand;
        use muqun_gateway::platform::discovery::{
            AgentAvailability, AgentDiscoveryInfo, AgentFeatures,
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut s = UiState::new(tx);
        s.start_cwd = TextEdit::new(""); // simulate empty cwd on cold start
        s.start_agent = "claude".into();

        let agent = AgentDiscoveryInfo {
            id: "claude".into(),
            name: "Claude Code".into(),
            kind: "claude".into(),
            status: AgentAvailability::Connected,
            enabled: true,
            endpoint: None,
            version: None,
            reason: None,
            models: Vec::new(),
            modes: Vec::new(),
            features: AgentFeatures {
                streaming: true,
                reasoning_effort: false,
                model_selection: true,
                tool_approvals: false,
                worktrees: false,
                revert: false,
                staged_revert: false,
                inbox: false,
                modes: true,
                skills: false,
                slash_commands: false,
                compaction: false,
                background_shells: false,
                attachments: false,
                attachments_by_path: false,
                prompt_suggestions: false,
                extra: Default::default(),
            },
        };

        s.on_agents(vec![agent]);

        // Verify that commands were emitted:
        // 1. LoadProjects
        // 2. ComposeCommand::Catalog
        let mut saw_load_projects = false;
        let mut saw_catalog = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                Command::LoadProjects { agent } => {
                    assert_eq!(agent, "claude");
                    saw_load_projects = true;
                }
                Command::Compose(ComposeCommand::Catalog { agent, .. }) => {
                    assert_eq!(agent, "claude");
                    saw_catalog = true;
                }
                _ => {}
            }
        }
        assert!(saw_load_projects, "expected LoadProjects on first launch");
        assert!(
            saw_catalog,
            "expected Catalog refresh on first launch even when start_cwd was empty"
        );
    }

    #[test]
    fn clean_error_message_strips_nested_agent_request_failed_prefixes() {
        use crate::model::inbox::clean_error_message;
        assert_eq!(
            clean_error_message(
                "Agent request failed: Agent request failed: Cursor ACP request rejected (code -32602): Invalid params"
            ),
            "Cursor ACP request rejected (code -32602): Invalid params"
        );
        assert_eq!(
            clean_error_message("Agent request failed: timeout"),
            "timeout"
        );
        assert_eq!(clean_error_message("Plain error"), "Plain error");
    }

    #[test]
    fn late_session_reads_cannot_claim_a_new_home_submission_or_steal_navigation() {
        use muqun_gateway::agents::ports::AgentSessionSnapshot;
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        s.open_session("previous");
        s.go(Mode::Home);
        home::pick_folder_path(&mut s, "/work/picked".into());
        home::pick_agent(&mut s, "copilot".into());
        s.switch_computer("mini".into());
        assert_eq!(s.start_cwd.text, "~");
        home::pick_folder_path(&mut s, "/remote/project".into());
        s.switch_computer("local".into());
        assert_eq!(s.start_cwd.text, "/work/picked");
        s.start_draft = TextEdit::new("work here");
        s.splash = None;
        let mut rt = rune::Runtime::new(s, view, (1440.0, 900.0), rune::Env::new(true, 1.0));
        for frame in 0..4 {
            rt.frame(frame as f64 / 60.0);
        }
        let (x, y) = rt.find("start").expect("Home start button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for frame in 4..12 {
            rt.frame(frame as f64 / 60.0);
        }
        let (_, token) = rt.state.pending_start.as_ref().expect("submit started");
        assert!(
            rt.find(&format!("echo-{token}")).is_some(),
            "the first prompt is painted before the backend replies"
        );
        let s = &mut rt.state;
        let (pending, token) = s.pending_start.clone().unwrap();
        assert_eq!(
            s.current().unwrap().directory.as_deref(),
            Some("/work/picked")
        );
        assert!(s.timelines.contains_key(&pending));
        let snapshot = |id| {
            Update::Snapshot(Box::new(AgentSessionSnapshot {
                info: session_fixture(id),
                timeline: vec![],
                permissions: vec![],
                forms: vec![],
                inbox: vec![],
                seq: 1,
            }))
        };
        s.apply_updates(vec![
            snapshot("previous"),
            Update::AgentSessions {
                agent: "copilot".into(),
                sessions: vec![],
            },
            Update::SessionCreated(Box::new(session_fixture("other")), Some(token + 1)),
        ]);
        assert_eq!(s.current().unwrap().asid.0, pending);
        assert_eq!(s.echoes_of(&pending).len(), 1);
        let mut sent_to = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Compose(crate::model::compose::ComposeCommand::Submit {
                target: crate::model::compose::Target::New { cwd, .. },
                ..
            }) = cmd
            {
                sent_to.push(cwd);
            }
        }
        assert_eq!(sent_to, [PathBuf::from("/work/picked")]);
        s.go(Mode::Home);
        s.apply_updates(vec![
            Update::SessionCreated(Box::new(session_fixture("created")), Some(token)),
            snapshot("created"),
            snapshot("previous"),
        ]);
        assert_eq!(s.mode, Mode::Home);
        assert_eq!(s.selected.as_deref(), Some("created"));
        assert_eq!(s.echoes_of("created").len(), 1);
        assert!(s.echoes_of("previous").is_empty());
    }

    #[test]
    fn submit_start_does_not_open_optimistic_placeholder_on_backend_and_cleans_up_on_failure() {
        use crate::model::commands::Command;
        use crate::model::compose::{ComposeCommand, ComposerUpdate, Target};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut s = UiState::new(tx);
        s.start_agent = "cursor".into();
        s.start_cwd = TextEdit::new("/tmp");
        s.start_draft = TextEdit::new("Hello Cursor");

        home::submit_start(&mut s);

        assert_eq!(s.selected.as_deref(), Some("new-1"));
        assert_eq!(s.sessions.len(), 1);
        assert_eq!(s.sessions[0].asid.0, "new-1");

        let mut saw_submit = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                Command::OpenSession(asid) => {
                    panic!("should not send OpenSession for optimistic placeholder {asid:?}");
                }
                Command::OpenTile(asid) => {
                    panic!("should not send OpenTile for optimistic placeholder {asid:?}");
                }
                Command::FocusSession(asid) => {
                    panic!("should not send FocusSession for optimistic placeholder {asid:?}");
                }
                Command::Compose(ComposeCommand::Submit {
                    token,
                    target:
                        Target::New {
                            model, mode, agent, ..
                        },
                    ..
                }) => {
                    assert_eq!(token, 1);
                    assert_eq!(agent, "cursor");
                    assert!(model.is_none());
                    assert!(mode.is_none());
                    saw_submit = true;
                }
                _ => {}
            }
        }
        assert!(saw_submit, "expected Submit command");

        // Simulate failed submission: optimistic session should be cleaned up and draft restored.
        s.apply_updates(vec![Update::Composer(Box::new(
            ComposerUpdate::Submitted {
                token: 1,
                ok: false,
            },
        ))]);
        assert!(s.sessions.is_empty());
        assert!(s.pending_start.is_none());
        assert_eq!(s.mode, Mode::Home);
        assert_eq!(s.start_draft.text, "Hello Cursor");
    }

    #[test]
    fn newly_installed_gateway_connects_only_from_an_idle_local_view() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        s.cfg.general.gateway_local_only = false;
        s.selected = None;
        s.tiles.clear();
        s.busy_since.clear();
        s.pending_start = None;
        s.pending_submit = None;
        s.term.open = false;
        s.start_draft = TextEdit::new("");
        s.on_action(UiAction::LocalGatewayReady);
        let mut connected = false;
        while let Ok(command) = rx.try_recv() {
            connected |=
                matches!(command, Command::SwitchComputer(ref target) if target == "local");
        }
        assert!(connected);
        s.cfg.current_computer = "work-mac".into();
        s.on_action(UiAction::LocalGatewayReady);
        assert!(rx.try_recv().is_err());
        s.cfg.current_computer = "local".into();
        s.start_draft = TextEdit::new("unfinished local work");
        s.on_action(UiAction::LocalGatewayReady);
        assert!(rx.try_recv().is_err());
        assert_eq!(s.start_draft.text, "unfinished local work");
        s.start_draft = TextEdit::new("");
        s.selected = Some("active-session".into());
        s.on_action(UiAction::LocalGatewayReady);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn toasts_deduplicate_and_errors_auto_expire() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut s = UiState::new(tx);
        s.toast("Saved", Some("/tmp/a.rs".into()));
        s.toast("Saved", Some("/tmp/a.rs".into()));
        assert_eq!(s.toasts.len(), 1);

        s.apply_updates(vec![Update::Error(UiError {
            message: "Agent request failed: Agent request failed: Boom".into(),
            detail: None,
            unreachable: false,
        })]);
        assert_eq!(s.error.as_ref().unwrap().message, "Boom");
        assert!(!s.expire_toasts());

        s.error_at = Some(std::time::Instant::now() - std::time::Duration::from_millis(6100));
        assert!(s.expire_toasts());
        assert!(s.error.is_none());
    }

    #[test]
    fn user_config_reload_updates_preferences_keymap_and_broken_warning() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut s = UiState::new(tx);
        while rx.try_recv().is_ok() {}
        s.cfg.ui.sidebar_width = 333.0;
        s.cfg
            .general
            .drafts
            .insert("start".into(), "keep me".into());

        // Broken syntax update surfaces error toast and sets user_config_broken.
        s.on_action(UiAction::UserConfigReloaded {
            config: None,
            broken: Some("line 4, column 2: expected value".into()),
            recovered: false,
            toast_error: Some("line 4, column 2: expected value".into()),
            manual: false,
        });
        assert_eq!(
            s.user_config_broken.as_deref(),
            Some("line 4, column 2: expected value")
        );
        assert!(s
            .toasts
            .iter()
            .any(|t| t.level == ToastLevel::Error && t.title == "Invalid config.json"));

        // Recovery updates user preferences, syncs keymap, triggers theme apply, and keeps UI state.
        let mut reloaded = crate::config::UserConfigFile::default();
        reloaded.general.language = crate::config::Language::Ja;
        reloaded.appearance.scheme = Scheme::Dark;
        reloaded.appearance.theme_id = "jade-tempest".into();
        reloaded.keymap.leader = "ctrl+g".into();
        s.on_action(UiAction::UserConfigReloaded {
            config: Some(Box::new(reloaded)),
            broken: None,
            recovered: true,
            toast_error: None,
            manual: false,
        });
        assert!(s.user_config_broken.is_none());
        assert_eq!(s.cfg.general.language, crate::config::Language::Ja);
        assert_eq!(s.cfg.ui.sidebar_width, 333.0);
        assert_eq!(s.cfg.general.drafts["start"], "keep me");
        assert_eq!(keymap::active_keymap().leader, "ctrl+g");
        assert!(matches!(
            rx.try_recv(),
            Ok(Command::ThemeApply(id, Scheme::Dark)) if id == "jade-tempest"
        ));

        // Open / Reload actions emit commands.
        s.open_user_config();
        assert!(matches!(rx.try_recv(), Ok(Command::OpenUserConfig)));
        s.reload_user_config();
        assert!(matches!(rx.try_recv(), Ok(Command::ReloadUserConfig)));
    }

    #[test]
    fn switching_computers_drops_the_previous_computers_reachability() {
        let (tx, _rx) = commands::channel();
        let mut s = UiState::new(tx);
        s.apply_updates(vec![
            Update::Error(UiError {
                message: "Could not reach computer: connection refused".into(),
                detail: None,
                unreachable: true,
            }),
            Update::HubLink(Some("connection refused".into())),
        ]);
        assert!(s.error.is_some() && s.hub_down.is_some());
        s.switch_computer("mini".into());
        assert!(s.error.is_none(), "the banner named the computer left");
        assert!(s.hub_down.is_none(), "the link row named the computer left");
    }

    #[test]
    fn focus_asks_for_a_connection_check_at_most_once_per_interval() {
        let (tx, mut rx) = commands::channel();
        let mut s = UiState::new(tx);
        let checks = |rx: &mut commands::CommandReceiver| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|c| matches!(c, Command::CheckConnection))
                .count()
        };
        s.check_connection_on_focus();
        s.check_connection_on_focus();
        assert_eq!(checks(&mut rx), 1);
        s.connection_checked_at = Some(std::time::Instant::now() - CONNECTION_CHECK_EVERY);
        s.check_connection_on_focus();
        assert_eq!(checks(&mut rx), 1);
    }

    #[test]
    fn an_unreachable_paired_computer_keeps_its_saved_name() {
        let (tx, mut rx) = commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.computers.insert(
            "srv-mini".into(),
            crate::config::ComputerProfile {
                name: "mini".into(),
                url: Some("http://10.0.0.9:8787".into()),
                token: Some("tok".into()),
                ..Default::default()
            },
        );
        s.switch_computer("srv-mini".into());
        while rx.try_recv().is_ok() {}
        // What the remote's peer list says when its `/api/meta` does not answer.
        s.apply_updates(vec![Update::Composer(Box::new(ComposerUpdate::Peers {
            peers: vec![PeerMention {
                server_id: "self".into(),
                name: "10.0.0.9".into(),
                reachable: true,
                revoked: false,
                current: true,
                url: Some("http://10.0.0.9:8787/".into()),
                machine_id: None,
            }],
        }))]);
        assert_eq!(s.computer_name("srv-mini"), "mini");
        assert!(
            !std::iter::from_fn(|| rx.try_recv().ok()).any(|c| matches!(c, Command::Edit(_))),
            "nothing is written to the config file on this path"
        );
        // Once it answers, the name it reports is taken.
        s.apply_updates(vec![Update::Composer(Box::new(ComposerUpdate::Peers {
            peers: vec![PeerMention {
                server_id: "self".into(),
                name: "mini-renamed".into(),
                reachable: true,
                revoked: false,
                current: true,
                url: None,
                machine_id: Some("srv-mini".into()),
            }],
        }))]);
        assert_eq!(s.computer_name("srv-mini"), "mini-renamed");
    }

    #[test]
    fn switching_to_remote_computer_keeps_this_computer_name_and_avoids_duplicate_remote() {
        let (tx, _rx) = commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.computers.insert(
            "mini-id".into(),
            crate::config::ComputerProfile {
                name: "mini".into(),
                url: Some("https://mini.example".into()),
                token: Some("tok".into()),
                ..Default::default()
            },
        );
        // 1. Local gateway reports this machine as "osk" and peers as ["mini"].
        s.apply_updates(vec![Update::Composer(Box::new(ComposerUpdate::Peers {
            peers: vec![
                PeerMention {
                    server_id: "self".into(),
                    name: "osk".into(),
                    reachable: true,
                    revoked: false,
                    current: true,
                    url: None,
                    machine_id: None,
                },
                PeerMention {
                    server_id: "mini-id".into(),
                    name: "mini".into(),
                    reachable: true,
                    revoked: false,
                    current: false,
                    url: Some("https://mini.example".into()),
                    machine_id: Some("mini-id".into()),
                },
            ],
        }))]);
        assert_eq!(s.computer_short_name("local"), "osk");

        // 2. Switch to remote "mini-id"; remote gateway reports itself as "self" ("mini")
        //    and its own unpaired peer ("coding").
        s.cfg.current_computer = "mini-id".into();
        s.apply_updates(vec![Update::Composer(Box::new(ComposerUpdate::Peers {
            peers: vec![
                PeerMention {
                    server_id: "self".into(),
                    name: "mini".into(),
                    reachable: true,
                    revoked: false,
                    current: true,
                    url: None,
                    machine_id: None,
                },
                PeerMention {
                    server_id: "coding-id".into(),
                    name: "coding".into(),
                    reachable: true,
                    revoked: false,
                    current: false,
                    url: Some("https://coding.example".into()),
                    machine_id: Some("coding-id".into()),
                },
            ],
        }))]);

        assert_eq!(s.computer_short_name("local"), "osk");
        let list = s.all_computers();
        let local_entry = list
            .iter()
            .find(|p| matches!(p.server_id.as_str(), "local" | "self"))
            .expect("local computer entry");
        assert_eq!(local_entry.name, "osk");
        let mini_entries: Vec<_> = list.iter().filter(|p| p.name == "mini").collect();
        assert_eq!(
            mini_entries.len(),
            1,
            "mini must not be duplicated: {list:?}"
        );
        assert_eq!(mini_entries[0].server_id, "mini-id");
        assert!(
            !list.iter().any(|p| p.server_id == "coding-id"),
            "remote gateway's own unpaired peers must not pollute local switcher: {list:?}"
        );
    }

    #[test]
    fn all_computers_ctrl_click_splits_cross_computer_and_same_computer_in_both_directions() {
        use rune::{Env, Mods, PhysicalInput, Runtime};

        let make_session = |asid: &str, title: &str, agent: &str, dir: &str, updated_ms: u64| {
            let mut info = session_fixture(asid);
            info.title = title.into();
            info.agent_id = agent.into();
            info.directory = Some(dir.into());
            info.updated_ms = updated_ms;
            info
        };

        // 1. Forward direction: viewing local ("osk-1"), sidebar = "all", Ctrl+Click "mini-1" on "mini".
        let (tx, mut rx) = commands::channel();
        let mut s = UiState::new(tx);
        s.splash = None;
        s.cfg.current_computer = "local".into();
        s.cfg.sidebar_computer = "all".into();
        s.local_computer_name = Some("osk".into());
        s.cfg.computers.insert(
            "mini".into(),
            crate::config::ComputerProfile {
                name: "mini".into(),
                url: Some("https://mini.example".into()),
                token: Some("tok-mini".into()),
                ..Default::default()
            },
        );
        let now = now_ms();
        s.sessions = vec![
            make_session("osk-1", "OSK Main", "codex", "/work/osk", now),
            make_session("osk-2", "OSK Second", "codex", "/work/osk", now - 10),
        ];
        s.computer_data.insert(
            "mini".into(),
            ComputerData {
                sessions: vec![
                    make_session("mini-1", "Mini Build", "claude", "/Users/ryu/mini", now - 5),
                    make_session(
                        "mini-2",
                        "Mini Fastlane",
                        "claude",
                        "/Users/ryu/mini",
                        now - 20,
                    ),
                ],
                ..Default::default()
            },
        );

        // Also exercise the post-switch_computer `[Tile::default()]` single-pane shape!
        s.tiles = vec![Tile::default()];
        s.open_session_on("local", "osk-1");
        assert!(!s.in_split());
        assert_eq!(s.current_computer(), "local");
        assert_eq!(s.selected.as_deref(), Some("osk-1"));
        while rx.try_recv().is_ok() {}

        // Render full Desktop UI and Ctrl+Click the remote "mini-1" row in the "All computers" sidebar!
        let mut rt = Runtime::new(s, view, (1440.0, 900.0), Env::new(true, 1.0));
        for f in 0..8 {
            rt.frame(f as f64 / 60.0);
        }
        let (mx, my) = rt
            .find("session-mini-mini-1")
            .expect("All computers sidebar must render mini-1 row");
        rt.physical_input(PhysicalInput::Modifiers(Mods {
            ctrl: true,
            ..Mods::default()
        }));
        rt.frame(8.0 / 60.0);
        rt.pointer_down(mx, my);
        rt.pointer_up(mx, my);
        rt.frame(9.0 / 60.0);
        rt.physical_input(PhysicalInput::Modifiers(Mods::default()));
        for f in 10..16 {
            rt.frame(f as f64 / 60.0);
        }

        let s = &mut rt.state;
        assert!(s.in_split(), "Ctrl+Click on mini-1 must enter split view");
        assert_eq!(
            s.current_computer(),
            "local",
            "Ctrl+Click must NOT switch_computer away from local workspace"
        );
        assert!(
            !s.computer_data.contains_key("local"),
            "osk-1 must NOT be stashed into computer_data[local]"
        );
        assert_eq!(s.tiles.len(), 2);
        assert_eq!(
            (s.tiles[0].asid.as_deref(), s.tile_computer(0).as_str()),
            (Some("osk-1"), "local")
        );
        assert_eq!(
            (s.tiles[1].asid.as_deref(), s.tile_computer(1).as_str()),
            (Some("mini-1"), "mini")
        );
        assert_eq!(s.focus, 1);
        assert_eq!(s.selected.as_deref(), Some("mini-1"));
        assert_eq!(s.active_session_computer(), "mini");

        let mut saw_switch_computer = false;
        let mut saw_bind_mini = false;
        let mut saw_open_tile_mini = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                Command::SwitchComputer(_) => saw_switch_computer = true,
                Command::BindSessionComputer { computer, asid }
                    if computer == "mini" && asid.0 == "mini-1" =>
                {
                    saw_bind_mini = true;
                }
                Command::OpenTile(asid) if asid.0 == "mini-1" => saw_open_tile_mini = true,
                _ => {}
            }
        }
        assert!(
            !saw_switch_computer,
            "must never emit SwitchComputer on split"
        );
        assert!(saw_bind_mini, "must bind mini-1 to mini computer");
        assert!(saw_open_tile_mini, "must open mini-1 tile");

        // Focusing between tile 0 (local) and tile 1 (mini) updates active_session_computer without wiping tiles.
        s.focus_tile(0);
        assert_eq!(s.tiles.len(), 2);
        assert_eq!(s.selected.as_deref(), Some("osk-1"));
        assert_eq!(s.active_session_computer(), "local");
        s.focus_tile(1);
        assert_eq!(s.selected.as_deref(), Some("mini-1"));
        assert_eq!(s.active_session_computer(), "mini");

        // Plain-clicking another session while ALREADY in_split() keeps split view intact!
        s.open_session_on("mini", "mini-2");
        assert_eq!(s.current_computer(), "local");
        assert_eq!(s.tiles.len(), 3);
        assert_eq!(
            (s.tiles[2].asid.as_deref(), s.tile_computer(2).as_str()),
            (Some("mini-2"), "mini")
        );

        // Same-computer Ctrl+Click in All computers also splits in the same window!
        s.open_in_tile_on("local", "osk-2");
        assert_eq!(s.tiles.len(), 4);
        assert_eq!(
            (s.tiles[3].asid.as_deref(), s.tile_computer(3).as_str()),
            (Some("osk-2"), "local")
        );

        // Persisted tile keys preserve cross-computer ownership and round-trip via restore_tiles.
        assert_eq!(
            s.cfg.ui.tiles,
            vec![
                "osk-1".to_string(),
                "session@mini:mini-1".to_string(),
                "session@mini:mini-2".to_string(),
                "osk-2".to_string(),
            ]
        );

        // Closing tiles down to 1 remaining remote tile ("mini-1") transitions cleanly while keeping its timeline!
        let mut tl = timeline::SessionTimeline::default();
        tl.replace(vec![serde_json::from_value(serde_json::json!({
            "id": "item-1",
            "message_id": "m-1",
            "role": "assistant",
            "part": {"type": "text", "text": "from mini"},
            "seq": 1,
            "updated_ms": 1,
            "ordinal": 0
        }))
        .unwrap()]);
        s.timelines.insert("mini-1".into(), tl);
        s.close_tile(3); // close osk-2
        s.close_tile(2); // close mini-2
        s.close_tile(0); // close osk-1 -> only mini-1 remains!
        assert!(!s.in_split());
        assert_eq!(s.current_computer(), "mini");
        assert_eq!(s.selected.as_deref(), Some("mini-1"));
        assert_eq!(
            s.timelines.get("mini-1").map(|t| t.items.len()),
            Some(1),
            "collapsing split to single remote tile must preserve its loaded timeline"
        );

        // 2. Reverse direction: viewing "mini-1" on "mini", sidebar = "all", open_in_tile_on("local", "osk-1")!
        s.open_in_tile_on("local", "osk-1");
        assert!(s.in_split());
        assert_eq!(
            s.current_computer(),
            "mini",
            "reverse cross-computer split must keep current_computer == mini without stashing mini-1"
        );
        assert_eq!(s.tiles.len(), 2);
        assert_eq!(
            (s.tiles[0].asid.as_deref(), s.tile_computer(0).as_str()),
            (Some("mini-1"), "mini")
        );
        assert_eq!(
            (s.tiles[1].asid.as_deref(), s.tile_computer(1).as_str()),
            (Some("osk-1"), "local")
        );
        assert_eq!(s.active_session_computer(), "local");
    }

    #[test]
    fn non_flat_config_edits_do_not_trigger_tool_group_loads() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.general.flat_tool_calls = true;
        let mut tl = timeline::SessionTimeline::default();
        tl.upsert(vec![muqun_gateway::agents::TimelineItem {
            id: "grp_1".into(),
            message_id: "m1".into(),
            role: muqun_gateway::agents::TimelineRole::Assistant,
            part: muqun_gateway::agents::AgentPart::ToolGroup(muqun_gateway::agents::ToolGroup {
                group_id: "grp_1".into(),
                first_item_id: "t1".into(),
                last_item_id: "t2".into(),
                sort_rank: 1,
                calls: 2,
                thoughts: 0,
                item_count: 2,
                failed: 0,
                first_failed_id: None,
                latest_failed: false,
                running: false,
                added: 0,
                removed: 0,
                duration_ms: None,
                latest: None,
                single_item: None,
                surfaced: vec![],
            }),
            seq: 1,
            updated_ms: 1,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }]);
        s.timelines.insert("s1".into(), tl);
        while rx.try_recv().is_ok() {}

        // Draft/sidebar/pin edits must not scan timelines or emit LoadToolGroup.
        s.edit(ConfigEdit::Draft {
            key: "s1".into(),
            text: "typing...".into(),
        });
        let cmds: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, Command::LoadTimelineGroup { .. })),
            "non-FlatToolCalls edit must not re-run sync_tool_grouping: {cmds:?}"
        );

        // FlatToolCalls edit still syncs and loads tool groups as expected.
        s.edit(ConfigEdit::FlatToolCalls(true));
        let cmds: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Command::LoadTimelineGroup { .. })),
            "FlatToolCalls edit must sync tool grouping"
        );
    }

    #[test]
    fn active_toasts_do_not_force_rebuilds_before_ttl() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.splash = None;
        s.toast("Saved", None);
        let mut rt = rune::Runtime::new(s, view, (900.0, 600.0), rune::Env::new(true, 1.0));
        rt.poll = Some(UiState::poll_frame);
        rt.set_system_reduced_motion(true);
        for _ in 0..5 {
            rt.frame(0.016);
        }
        let commits_after_settle = rt.stats.commits;
        for _ in 0..10 {
            rt.frame(0.016);
        }
        assert_eq!(
            rt.stats.commits, commits_after_settle,
            "waiting toast must not trigger per-frame commits"
        );
        rt.state.toasts[0].created_at =
            std::time::Instant::now() - std::time::Duration::from_millis(3600);
        rt.frame(0.016);
        assert!(rt.state.toasts.is_empty());
        assert!(rt.stats.commits > commits_after_settle);
    }

    #[test]
    fn custom_theme_preserves_system_scheme_after_omarchy_light_and_follows_dark_transition() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.splash = None;
        s.cfg.appearance.scheme = Scheme::System;

        let manifest: Arc<crate::theme::pack::Manifest> = Arc::new(
            serde_json::from_str(crate::theme::COVER_COURIER_JSON).expect("cover-courier manifest"),
        );

        // 1. User is on `system-omarchy` during daytime Light mode (`applied.scheme == Light`).
        let mut omarchy_manifest = (*manifest).clone();
        omarchy_manifest.id = crate::theme::omarchy::ID.to_string();
        s.on_theme(ThemeUpdate::Applied(crate::theme::apply::AppliedTheme {
            manifest: Arc::new(omarchy_manifest),
            scheme: Scheme::Light,
            images: Default::default(),
            sizes: Default::default(),
            glyphs: Default::default(),
            requested: std::time::Instant::now(),
        }));
        assert_eq!(
            s.cfg.appearance.scheme,
            Scheme::System,
            "applying system-omarchy in Light mode must never overwrite Scheme::System"
        );
        assert!(!s.is_dark(false));

        // 2. User switches to a custom theme (`orbital-console`) while system is still Light.
        let mut custom_manifest = (*manifest).clone();
        custom_manifest.id = "orbital-console".to_string();
        let requested_scheme = s.cfg.appearance.scheme;
        assert_eq!(requested_scheme, Scheme::System);
        s.on_theme(ThemeUpdate::Applied(crate::theme::apply::AppliedTheme {
            manifest: Arc::new(custom_manifest),
            scheme: requested_scheme,
            images: Default::default(),
            sizes: Default::default(),
            glyphs: Default::default(),
            requested: std::time::Instant::now(),
        }));
        assert_eq!(s.cfg.appearance.theme_id, "orbital-console");
        assert_eq!(s.cfg.appearance.scheme, Scheme::System);

        // 3. System starts in Light mode (`Env::new(false, 1.0)`), then transitions to Dark mode.
        let mut rt = rune::Runtime::new(s, view, (900.0, 600.0), rune::Env::new(false, 1.0));
        rt.frame(0.016);
        assert!(
            !rt.state.effective_dark(),
            "custom theme must render Light when OS is Light"
        );

        // Live Omarchy palette mode change flips Desktop to Dark even before portal event arrives,
        // and flips back to Light when Omarchy changes back.
        rt.state.on_theme(ThemeUpdate::SystemModeChanged(true));
        rt.invalidate();
        rt.frame(0.016);
        assert!(
            rt.state.effective_dark(),
            "Omarchy SystemModeChanged(true) must flip custom theme to Dark"
        );
        rt.state.on_theme(ThemeUpdate::SystemModeChanged(false));
        rt.invalidate();
        rt.frame(0.016);
        assert!(
            !rt.state.effective_dark(),
            "Omarchy SystemModeChanged(false) must flip custom theme back to Light"
        );

        // Portal/OS live dark-mode transition (`set_system_dark`) also drives custom theme cleanly
        // and clears any earlier Omarchy override when the portal reports a fresh change.
        rt.state.on_theme(ThemeUpdate::SystemModeChanged(false));
        rt.set_system_dark(true);
        rt.frame(0.016);
        assert!(
            rt.state.effective_dark(),
            "OS portal transition to Dark must flip custom theme to Dark without clicking System"
        );
        rt.set_system_dark(false);
        rt.frame(0.016);
        assert!(
            !rt.state.effective_dark(),
            "OS portal transition back to Light must flip custom theme to Light"
        );
    }
}
