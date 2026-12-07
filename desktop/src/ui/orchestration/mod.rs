//! MAO (Multi-Agent Orchestration · 智能编排) UI: settings, controls, and a
//! view of the Coder ⇄ Reviewer runs the gateway executes.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use muqun_gateway::agents::{
    order_efforts, AgentPart, AgentSessionId, AgentSessionStatus, ModelRef, TimelineRole,
    ToolCallStatus,
};
use muqun_gateway::platform::discovery::AgentDiscoveryInfo;
use rune::{col, el, icon, row, text, Color, El, TextEdit, TextStyle, Tx};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Kit, Menu, MenuEntry, MenuItem,
    Placement, ScrollBar, TextInput,
};

use crate::config::{ConfigEdit, Language, MaoPrefs, MaoRoleConfig, MaoSessionOverride};
use crate::hub::CatalogView;
use crate::model::commands::Command;
use crate::model::compose::{ComposeCommand, Deliver, Target};

use super::agents::{self, Standing};
use super::copy::{tr, tr_ref};
use super::labels::{bare_catalog_id, catalog_model_info, format_model_name, readable_catalog_id};
use super::parts::glyphs;
use super::{ago, composer, now_ms, Mode, OpenMenu, Slot, ToastLevel, UiState};

// The submodules name these as `super::art::…` and so on.
use super::{art, icons, model_picker, parts, timeline, AdoptionRead, SettingsTab};

mod actions;
mod banner;
pub(crate) mod bots;
mod bots_view;
mod composer_bar;
mod control;
mod detail;
mod gateway;
mod items_view;
mod live;
mod page;
mod prefs;
mod record_view;
mod scheduling_view;
mod settings_view;
mod window;
mod wire;

pub use banner::*;
pub use composer_bar::*;
pub use control::*;
use detail::*;
pub use gateway::*;
pub use live::*;
pub use page::*;
pub use prefs::*;
pub use settings_view::*;
pub use window::*;
pub use wire::*;

#[cfg(test)]
mod tests;

const MAX_W: f32 = 1760.0;
const STACK_AT: f32 = 900.0;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MaoRole {
    pub agent: String,
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MaoPhase {
    Coding { round: u8 },
    Reviewing { round: u8 },
    Approved { round: u8, summary: String },
    ChangesRequested { round: u8, feedback: String },
    Failed { error: String },
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MaoStepKind {
    #[serde(alias = "Plan")]
    Route,
    Coding,
    #[serde(alias = "Integrate")]
    Advisor,
    Review,
    Rework,
    Verdict,
    Failover,
    System,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MaoStep {
    pub kind: MaoStepKind,
    pub round: u8,
    pub title: String,
    pub detail: String,
    pub status: &'static str,
    pub asid: Option<String>,
    pub time_ms: u64,
}

impl<'de> serde::Deserialize<'de> for MaoStep {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        struct Wire {
            kind: MaoStepKind,
            round: u8,
            title: String,
            detail: String,
            status: String,
            asid: Option<String>,
            time_ms: u64,
        }
        let wire = Wire::deserialize(deserializer)?;
        let status = match wire.status.as_str() {
            "completed" | "done" => "completed",
            "warning" => "warning",
            "failed" => "failed",
            "cancelled" => "cancelled",
            _ => "running",
        };
        Ok(Self {
            kind: wire.kind,
            round: wire.round,
            title: wire.title,
            detail: wire.detail,
            status,
            asid: wire.asid,
            time_ms: wire.time_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MaoDeliverableFile {
    pub path: String,
    pub additions: usize,
    pub deletions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MaoFinding {
    pub severity: String,
    pub location: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoCandidateStatus {
    pub agent: String,
    pub model: Option<String>,
    pub health: String,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_pct: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoRouteDecision {
    pub engine: String,
    pub action: String,
    pub cache_warm: bool,
    pub skip_review: bool,
    pub chosen_agent: String,
    pub chosen_model: Option<String>,
    pub reason: String,
    pub latency_ms: u64,
    pub candidates: Vec<MaoCandidateStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoSubtaskView {
    pub task_id: String,
    pub title: String,
    pub goal: String,
    pub kind: String,
    pub state: String,
    pub agent_id: Option<String>,
    pub asid: Option<String>,
    pub machine: Option<String>,
    pub summary: Option<String>,
    pub progress: Option<String>,
    pub updated_ms: u64,
}

/// The gateway's one-line account of a run (`attention` in its view): what is
/// happening, whether it needs the user, and what the user may do now.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoAttention {
    pub state: String,
    /// English; shown only for a `code` this desktop does not know.
    pub line: String,
    pub actions: Vec<String>,
    /// Which situation `line` describes; the desktop words it itself.
    pub code: String,
    pub params: MaoAttentionParams,
}

/// The numbers an attention line uses; absent when it uses none.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoAttentionParams {
    pub round: Option<u64>,
    pub max_rounds: Option<u64>,
    pub count: Option<u64>,
    pub item: Option<String>,
    pub title: Option<String>,
    pub resets_at_ms: Option<u64>,
    pub command: Option<String>,
    pub agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoRun {
    pub id: String,
    pub computer: String,
    pub goal: String,
    pub cwd: String,
    pub coder: MaoRole,
    pub reviewer: MaoRole,
    pub coder_asid: String,
    pub reviewer_asid: Option<String>,
    pub base_commit: Option<String>,
    pub base_commits: std::collections::BTreeMap<String, String>,
    pub round: u8,
    pub max_rounds: u8,
    pub phase: MaoPhase,
    pub files: Vec<MaoDeliverableFile>,
    pub coder_summary: String,
    pub review_summary: String,
    pub findings: Vec<MaoFinding>,
    pub steps: Vec<MaoStep>,
    pub route_decision: Option<MaoRouteDecision>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_statuses: Vec<MaoCandidateStatus>,
    #[serde(default)]
    pub model_led: bool,
    pub skip_review: bool,
    pub advisor_agent: Option<String>,
    pub advisor_asid: Option<String>,
    pub advisor_running: bool,
    pub advisor_summary: String,
    pub subtasks: Vec<MaoSubtaskView>,
    pub expanded: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// The gateway's revision of this run; 0 from a gateway that keeps none.
    pub rev: u64,
    pub attention: Option<MaoAttention>,
    /// Read tolerantly: a stored value no version can read becomes the
    /// default, and the run still loads.
    #[serde(default, deserialize_with = "wire::lenient_v2")]
    pub v2: MaoV2,
}

impl Default for MaoRun {
    fn default() -> Self {
        Self {
            id: String::new(),
            computer: "local".into(),
            goal: String::new(),
            cwd: String::new(),
            coder: MaoRole {
                agent: String::new(),
                model: None,
                machine: None,
            },
            reviewer: MaoRole {
                agent: String::new(),
                model: None,
                machine: None,
            },
            coder_asid: String::new(),
            reviewer_asid: None,
            base_commit: None,
            base_commits: std::collections::BTreeMap::new(),
            round: 1,
            max_rounds: 2,
            phase: MaoPhase::Coding { round: 1 },
            files: Vec::new(),
            coder_summary: String::new(),
            review_summary: String::new(),
            findings: Vec::new(),
            steps: Vec::new(),
            route_decision: None,
            worker_statuses: Vec::new(),
            model_led: false,
            skip_review: false,
            advisor_agent: None,
            advisor_asid: None,
            advisor_running: false,
            advisor_summary: String::new(),
            subtasks: Vec::new(),
            expanded: false,
            created_ms: 0,
            updated_ms: 0,
            rev: 0,
            attention: None,
            v2: MaoV2::default(),
        }
    }
}

impl MaoRun {
    pub fn is_active(&self) -> bool {
        matches!(
            self.phase,
            MaoPhase::Coding { .. } | MaoPhase::Reviewing { .. }
        ) || self.advisor_running
    }

    pub fn needs_attention(&self) -> bool {
        matches!(
            self.phase,
            MaoPhase::ChangesRequested { .. } | MaoPhase::Failed { .. }
        )
    }

    pub fn session_group_key(&self) -> &str {
        if !self.coder_asid.is_empty() && !self.coder_asid.starts_with("new-") {
            self.coder_asid.as_str()
        } else {
            self.id.as_str()
        }
    }

    pub fn is_boilerplate_review_summary(text: &str) -> bool {
        let t = text.trim();
        t.starts_with("Completed by Lead Model")
            || t.starts_with("Completed by Shepherd")
            || t.eq_ignore_ascii_case("model-led")
    }

    pub fn has_external_review(&self) -> bool {
        if self.reviewer.agent.trim().is_empty() {
            return false;
        }
        if self.reviewer_asid.is_some()
            || matches!(
                self.phase,
                MaoPhase::Reviewing { .. } | MaoPhase::ChangesRequested { .. }
            )
            || !self.findings.is_empty()
        {
            return true;
        }
        if self.model_led || Self::is_boilerplate_review_summary(&self.review_summary) {
            return false;
        }
        true
    }

    pub fn clean_review_summary(&self) -> &str {
        let t = self.review_summary.trim();
        if Self::is_boilerplate_review_summary(t) {
            ""
        } else {
            t
        }
    }

    pub fn workspace_files(&self) -> Vec<MaoDeliverableFile> {
        self.files
            .iter()
            .filter(|f| {
                !muqun_gateway::orchestration::is_ephemeral_scratch_path(&self.cwd, &f.path)
            })
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Active,
    Review,
    Done,
}

impl Filter {
    const ALL: [Filter; 4] = [Filter::All, Filter::Active, Filter::Review, Filter::Done];

    fn word(self, language: Language) -> &'static str {
        match self {
            Filter::All => tr_ref(language, "All"),
            Filter::Active => tr_ref(language, "Running"),
            Filter::Review => tr_ref(language, "Needs decision"),
            Filter::Done => tr_ref(language, "Completed"),
        }
    }

    fn keeps(self, run: &MaoRun) -> bool {
        match self {
            Filter::All => true,
            Filter::Active => run.is_active(),
            Filter::Review => run.needs_attention(),
            Filter::Done => matches!(self_phase(&run.phase), PhaseBucket::Done),
        }
    }
}

enum PhaseBucket {
    Done,
    Other,
}

fn self_phase(phase: &MaoPhase) -> PhaseBucket {
    match phase {
        MaoPhase::Approved { .. } | MaoPhase::Cancelled => PhaseBucket::Done,
        _ => PhaseBucket::Other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuSection {
    Machine,
    Rounds,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaoMenuAnchor {
    StartComposer,
    SessionComposer,
    Page,
    Settings,
    Dock(Slot),
}

impl MaoMenuAnchor {
    pub fn slot(self) -> Slot {
        match self {
            Self::StartComposer | Self::Page | Self::Settings => Slot::Start,
            Self::SessionComposer => Slot::Session,
            Self::Dock(slot) => slot,
        }
    }

    fn pill_key(self) -> &'static str {
        match self {
            Self::StartComposer => "mao-reviewer-pill-start",
            Self::SessionComposer => "mao-reviewer-pill-session",
            Self::Page => "mao-reviewer-pill-page",
            Self::Settings => "mao-reviewer-pill-settings",
            Self::Dock(Slot::Start) => "mao-reviewer-pill-dock-start",
            Self::Dock(Slot::Session) => "mao-reviewer-pill-dock-session",
        }
    }

    fn menu_key(self) -> &'static str {
        match self {
            Self::StartComposer => "mao-reviewer-start",
            Self::SessionComposer => "mao-reviewer-session",
            Self::Page => "mao-reviewer-page",
            Self::Settings => "mao-reviewer-settings",
            Self::Dock(Slot::Start) => "mao-reviewer-dock-start",
            Self::Dock(Slot::Session) => "mao-reviewer-dock-session",
        }
    }
}

/// A Shepherd settings request in flight.
#[derive(Debug, Clone, Copy)]
pub enum SettingsTicket {
    Read,
    Write,
}

type SettingsFields = serde_json::Map<String, serde_json::Value>;

/// One gateway's Shepherd settings, as this computer knows them. Edits go
/// out one write at a time: what is shown is `fields` with the keys of the
/// write in flight and then the held edits laid over it.
#[derive(Debug, Clone, Default)]
pub struct GatewaySettings {
    /// The gateway's revision and fields, as last heard.
    pub rev: u64,
    pub fields: SettingsFields,
    /// The keys of the write in flight, if any.
    pub writing: Option<SettingsFields>,
    /// Edits made while a write was in flight, sent after its answer.
    pub held: SettingsFields,
    /// The ticket of the latest write answer taken: a read sent before it
    /// knows older settings.
    pub written_by: u64,
}

impl GatewaySettings {
    /// What the user sees: the gateway's fields under the unanswered edits.
    fn shown(&self) -> SettingsFields {
        let mut shown = self.fields.clone();
        for (key, value) in self.writing.iter().flatten().chain(&self.held) {
            shown.insert(key.clone(), value.clone());
        }
        shown
    }

    /// Take the gateway's settings when they are newer than those held, or
    /// `always` (a read answer).
    fn hear(&mut self, settings: &serde_json::Value, always: bool) -> bool {
        let Some(rev) = settings.get("rev").and_then(|v| v.as_u64()) else {
            return false;
        };
        if !always && rev <= self.rev {
            return false;
        }
        self.rev = rev;
        for key in SETTINGS_KEYS {
            if let Some(value) = settings.get(key) {
                self.fields.insert(key.into(), value.clone());
            }
        }
        true
    }
}

const SETTINGS_KEYS: [&str; 3] = ["enabled", "shepherd_pool", "agent_pool"];

#[derive(Debug)]
pub struct View {
    pub runs: Vec<MaoRun>,
    pub selected_run: Option<String>,
    pub filter: Filter,
    pub menu_section: Option<MenuSection>,
    pub pool_add_agent: Option<String>,
    pub reviewer_catalogs: HashMap<String, Arc<CatalogView>>,
    pub catalog_requests: HashMap<u64, String>,
    pub synced_computers: HashSet<String>,
    /// Computers whose gateway sends run changes as they happen
    /// (`agent_orchestration_events_v1`); the others are polled.
    pub live_computers: HashSet<String>,
    /// Computers whose gateway holds the Shepherd settings
    /// (`agent_orchestration_settings_v1`), and what is known of them.
    pub settings: HashMap<String, GatewaySettings>,
    /// Edits made before this computer's gateway settings were read: sent
    /// (or seeded) when the read answers, kept local if it fails.
    pub settings_unread: SettingsFields,
    /// This computer's gateway said it has no Shepherd settings; edits stay
    /// local without asking again until its feed reconnects.
    pub settings_unsupported: bool,
    /// Settings requests in flight, by ticket, with the computer each went to.
    pub settings_tickets: HashMap<u64, (String, SettingsTicket)>,
    pub enabled_sessions: HashSet<String>,
    pub gateway_start_tokens: HashMap<u64, (String, u64)>,
    pub pending_start_runs: HashMap<String, (String, u64)>,
    pub preserved_titles: HashMap<String, String>,
    pub last_gateway_poll_ms: u64,
    pub rework_note: TextEdit,
    pub rework_note_run: Option<String>,
    pub excluded_findings: HashMap<String, HashSet<usize>>,
    pub finding_severity_filter: Option<&'static str>,
    pub expanded_findings: HashMap<String, HashSet<usize>>,
    pub expanded_file_groups: HashMap<String, HashSet<String>>,
    pub expanded_details: HashMap<String, bool>,
    pub expanded_turns: HashSet<String>,
    pub dismissed_runs: HashSet<String>,
    pub dismissed_quota_banners: HashSet<String>,
    pub bots: bots::Bots,
    /// Commands sent for run buttons, by ticket, until their answer.
    pub control_tickets: HashMap<u64, actions::ControlPress>,
}

fn runs_state_path() -> Option<PathBuf> {
    let (_, data_dir) = crate::platform::directories().ok()?;
    Some(data_dir.join("orchestration-runs.json"))
}

fn load_persisted_runs() -> Vec<MaoRun> {
    if cfg!(test) {
        return Vec::new();
    }
    let Some(path) = runs_state_path() else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_persisted_runs(&raw)
}

fn parse_persisted_runs(raw: &str) -> Vec<MaoRun> {
    let runs: Vec<MaoRun> = serde_json::from_str(raw).unwrap_or_default();
    runs.into_iter()
        .filter(|r| r.id.starts_with("o_"))
        .collect()
}

fn persist_runs(s: &UiState) {
    if cfg!(test) || s.demo {
        return;
    }
    let Some(path) = runs_state_path() else {
        return;
    };
    let len = s.orchestration.runs.len();
    let keep: Vec<MaoRun> = s.orchestration.runs[len.saturating_sub(40)..].to_vec();
    type Slot = (
        std::sync::Mutex<Option<(PathBuf, Vec<MaoRun>)>>,
        std::sync::Condvar,
    );
    static WRITER: std::sync::OnceLock<std::sync::Arc<Slot>> = std::sync::OnceLock::new();
    let slot = WRITER.get_or_init(|| {
        let pair: std::sync::Arc<Slot> =
            std::sync::Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
        let worker = pair.clone();
        let _ = std::thread::Builder::new()
            .name("muqun-mao-persist".into())
            .spawn(move || {
                let (lock, cvar) = &*worker;
                loop {
                    let (path, runs) = {
                        let mut pending = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while pending.is_none() {
                            pending = cvar.wait(pending).unwrap_or_else(|e| e.into_inner());
                        }
                        pending.take().unwrap()
                    };
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Ok(json) = serde_json::to_string_pretty(&runs) {
                        let tmp = path.with_extension("json.tmp");
                        if std::fs::write(&tmp, json).is_ok() {
                            let _ = std::fs::rename(tmp, path);
                        }
                    }
                }
            });
        pair
    });
    let (lock, cvar) = &**slot;
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some((path, keep));
    cvar.notify_one();
}

impl Default for View {
    fn default() -> Self {
        let runs = load_persisted_runs();
        let selected_run = runs.last().map(|r| r.id.clone());
        let enabled_sessions = runs
            .iter()
            .filter(|r| !r.coder_asid.is_empty() && !r.coder_asid.starts_with("new-"))
            .map(|r| r.coder_asid.clone())
            .collect();
        Self {
            runs,
            selected_run,
            filter: Filter::default(),
            menu_section: None,
            pool_add_agent: None,
            reviewer_catalogs: HashMap::new(),
            catalog_requests: HashMap::new(),
            synced_computers: HashSet::new(),
            live_computers: HashSet::new(),
            settings: HashMap::new(),
            settings_unread: SettingsFields::new(),
            settings_unsupported: false,
            settings_tickets: HashMap::new(),
            enabled_sessions,
            gateway_start_tokens: HashMap::new(),
            pending_start_runs: HashMap::new(),
            preserved_titles: HashMap::new(),
            last_gateway_poll_ms: 0,
            rework_note: TextEdit::new(""),
            rework_note_run: None,
            excluded_findings: HashMap::new(),
            finding_severity_filter: None,
            expanded_findings: HashMap::new(),
            expanded_file_groups: HashMap::new(),
            expanded_details: HashMap::new(),
            expanded_turns: HashSet::new(),
            dismissed_runs: HashSet::new(),
            dismissed_quota_banners: HashSet::new(),
            bots: Default::default(),
            control_tickets: HashMap::new(),
        }
    }
}

impl View {
    pub fn is_session_enabled(&self, asid: &str) -> bool {
        self.enabled_sessions.contains(asid)
    }

    pub fn tracked_asids(&self) -> Vec<AgentSessionId> {
        let mut out = Vec::new();
        let mut push_id = |raw: &str| {
            if !raw.is_empty() && !raw.starts_with("new-") {
                let id = AgentSessionId(raw.to_string());
                if !out.contains(&id) {
                    out.push(id);
                }
            }
        };
        for run in &self.runs {
            push_id(&run.coder_asid);
            if let Some(ref rev) = run.reviewer_asid {
                push_id(rev);
            }
            if let Some(ref adv) = run.advisor_asid {
                push_id(adv);
            }
            for sub in &run.subtasks {
                if let Some(ref a) = sub.asid {
                    push_id(a);
                }
            }
        }
        out
    }

    /// True when `asid` is an internal MAO child session (Reviewer, Advisor, or
    /// delegated MAO subtask) and NOT a user's primary orchestrated session.
    /// Used by the sidebar to keep Recent Sessions focused on primary sessions.
    pub fn is_internal_child_session(&self, asid: &str) -> bool {
        if asid.is_empty() {
            return false;
        }
        if self.runs.iter().any(|r| r.coder_asid == asid) {
            return false;
        }
        self.runs.iter().any(|r| {
            r.reviewer_asid.as_deref() == Some(asid)
                || r.advisor_asid.as_deref() == Some(asid)
                || r.subtasks
                    .iter()
                    .any(|sub| sub.asid.as_deref() == Some(asid))
                || r.steps.iter().any(|st| {
                    matches!(st.kind, MaoStepKind::Review | MaoStepKind::Advisor)
                        && st.asid.as_deref() == Some(asid)
                })
        })
    }

    /// Return the primary coder session id owning an internal MAO child session.
    pub fn parent_session_of(&self, asid: &str) -> Option<&str> {
        if !self.is_internal_child_session(asid) {
            return None;
        }
        self.runs.iter().rev().find_map(|r| {
            let owns = r.reviewer_asid.as_deref() == Some(asid)
                || r.advisor_asid.as_deref() == Some(asid)
                || r.subtasks
                    .iter()
                    .any(|sub| sub.asid.as_deref() == Some(asid))
                || r.steps.iter().any(|st| {
                    matches!(st.kind, MaoStepKind::Review | MaoStepKind::Advisor)
                        && st.asid.as_deref() == Some(asid)
                });
            if owns
                && !r.coder_asid.is_empty()
                && !r.coder_asid.starts_with("new-")
                && r.coder_asid != asid
            {
                Some(r.coder_asid.as_str())
            } else {
                None
            }
        })
    }

    pub fn is_tracked(&self, asid: &str) -> bool {
        self.runs.iter().any(|run| {
            run.coder_asid == asid
                || run.reviewer_asid.as_deref() == Some(asid)
                || run.advisor_asid.as_deref() == Some(asid)
                || run
                    .subtasks
                    .iter()
                    .any(|sub| sub.asid.as_deref() == Some(asid))
        })
    }

    pub fn run_for_session(&self, asid: &str) -> Option<&MaoRun> {
        self.runs.iter().rfind(|run| {
            run.coder_asid == asid
                || run.reviewer_asid.as_deref() == Some(asid)
                || run.advisor_asid.as_deref() == Some(asid)
                || run
                    .subtasks
                    .iter()
                    .any(|sub| sub.asid.as_deref() == Some(asid))
        })
    }

    /// Group runs by primary session (`coder_asid`), newest session first.
    /// Each entry returns `(latest_run, total_turns_in_session)`.
    pub fn grouped_sessions(&self, filter: Filter) -> Vec<(&MaoRun, usize)> {
        let mut seen: Vec<(&str, &MaoRun, usize)> = Vec::new();
        for run in self.runs.iter().rev() {
            let key = run.session_group_key();
            if let Some(entry) = seen.iter_mut().find(|(k, _, _)| *k == key) {
                entry.2 += 1;
            } else {
                seen.push((key, run, 1));
            }
        }
        let mut grouped: Vec<(&MaoRun, usize)> = seen
            .into_iter()
            .filter(|(_, latest, _)| filter.keeps(latest))
            .map(|(_, latest, count)| (latest, count))
            .collect();
        if filter == Filter::All {
            grouped.sort_by_key(|(run, _)| {
                let priority: u8 = if run.needs_attention() {
                    0
                } else if run.is_active() {
                    1
                } else {
                    2
                };
                (priority, std::cmp::Reverse(run.updated_ms))
            });
        }
        grouped
    }

    /// All historical runs belonging to the same primary session as `run`, newest first.
    pub fn turns_for_group<'a>(&'a self, group_key: &str) -> Vec<&'a MaoRun> {
        self.runs
            .iter()
            .rev()
            .filter(|r| r.session_group_key() == group_key)
            .collect()
    }

    pub fn active_count(&self) -> usize {
        self.grouped_sessions(Filter::Active).len()
    }

    pub fn row_working(&self, asid: &str) -> bool {
        self.run_for_session(asid).is_some_and(|r| r.is_active())
    }

    pub fn row_status(&self, asid: &str, language: Language) -> Option<String> {
        let run = self.run_for_session(asid)?;
        let label = match &run.phase {
            MaoPhase::Coding { round } => {
                format!("{} #{}", tr_ref(language, "Shepherd · Coding"), round)
            }
            MaoPhase::Reviewing { round } => {
                format!("{} #{}", tr_ref(language, "Shepherd · Reviewing"), round)
            }
            MaoPhase::Approved { .. } => tr(language, "Shepherd · Approved"),
            MaoPhase::ChangesRequested { .. } => tr(language, "Shepherd · Changes requested"),
            MaoPhase::Failed { .. } => tr(language, "Shepherd · Failed"),
            MaoPhase::Cancelled => tr(language, "Shepherd · Stopped"),
        };
        Some(label)
    }
}

fn concise_excerpt(text: &str, max_chars: usize) -> String {
    let clean = text.trim();
    match clean.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", clean[..idx].trim_end()),
        None => clean.to_string(),
    }
}

fn usable_agents(s: &UiState) -> Vec<AgentDiscoveryInfo> {
    let list: Vec<AgentDiscoveryInfo> = agents::by_standing(&s.agents)
        .into_iter()
        .filter_map(|(a, standing)| (standing == Standing::Usable).then_some(a))
        .collect();
    if list.is_empty() {
        s.agents.clone()
    } else {
        list
    }
}

pub fn default_reviewer_agent(s: &UiState, coder_agent: &str) -> String {
    let usable = usable_agents(s);
    if usable.is_empty() {
        return coder_agent.to_string();
    }
    for preferred in ["codex", "claude", "opencode"] {
        if preferred != coder_agent && usable.iter().any(|a| a.id == preferred) {
            return preferred.to_string();
        }
    }
    usable
        .iter()
        .find(|a| a.id != coder_agent)
        .or_else(|| usable.first())
        .map(|a| a.id.clone())
        .unwrap_or_else(|| coder_agent.to_string())
}

fn active_coder_agent(s: &UiState, slot: Slot) -> String {
    match slot {
        Slot::Session => s
            .current()
            .map(|info| info.agent_id.clone())
            .unwrap_or_else(|| s.start_agent.clone()),
        Slot::Start => s.start_agent.clone(),
    }
}

fn slot_asid(s: &UiState, slot: Slot) -> Option<&str> {
    match slot {
        Slot::Start => None,
        Slot::Session => s
            .selected
            .as_deref()
            .filter(|id| !id.is_empty() && !id.starts_with("new-")),
    }
}

fn has_session_config_override(s: &UiState, asid: Option<&str>) -> bool {
    asid.and_then(|id| s.cfg.ui.mao.session_configs.get(id))
        .is_some_and(|ov| !ov.is_empty())
}

pub fn effective_max_rounds(s: &UiState, asid: Option<&str>) -> u8 {
    asid.and_then(|id| s.cfg.ui.mao.session_configs.get(id))
        .and_then(|ov| ov.max_rounds)
        .unwrap_or(s.cfg.ui.mao.max_rounds)
        .clamp(1, 5)
}

pub fn effective_auto_failover(s: &UiState, asid: Option<&str>) -> bool {
    asid.and_then(|id| s.cfg.ui.mao.session_configs.get(id))
        .and_then(|ov| ov.auto_failover)
        .unwrap_or(s.cfg.ui.mao.auto_failover)
}

pub fn effective_auto_review(s: &UiState, asid: Option<&str>) -> bool {
    asid.and_then(|id| s.cfg.ui.mao.session_configs.get(id))
        .and_then(|ov| ov.auto_review)
        .unwrap_or(s.cfg.ui.mao.auto_review)
}

pub fn effective_reviewer_for(s: &UiState, coder_agent: &str, asid: Option<&str>) -> MaoRole {
    let usable = usable_agents(s);
    let session_cfg = asid
        .and_then(|id| s.cfg.ui.mao.session_configs.get(id))
        .and_then(|ov| ov.reviewer.as_ref());
    if let Some(cfg) = session_cfg.or(s.cfg.ui.mao.reviewer.as_ref()) {
        let valid = usable.is_empty() || usable.iter().any(|a| a.id == cfg.agent);
        if valid {
            let model = match cfg.model.as_ref() {
                Some(m) if !model_in_options(s, &cfg.agent, &m.model_id) => {
                    preferred_strong_reviewer_model(s, &cfg.agent)
                }
                Some(m) => Some(m.clone()),
                None => preferred_strong_reviewer_model(s, &cfg.agent),
            };
            return MaoRole {
                agent: cfg.agent.clone(),
                model,
                machine: cfg.machine.clone(),
            };
        }
    }
    for prefer_different in [true, false] {
        for entry in &s.cfg.ui.mao.shepherd_pool {
            if entry.agent.trim().is_empty() {
                continue;
            }
            let same = entry.agent.eq_ignore_ascii_case(coder_agent);
            if (prefer_different && same) || (!prefer_different && !same) {
                continue;
            }
            let valid = entry.machine.is_some()
                || usable.is_empty()
                || usable
                    .iter()
                    .any(|a| a.id.eq_ignore_ascii_case(&entry.agent));
            if !valid {
                continue;
            }
            if entry.machine.is_none()
                && agent_limits_exhausted(s, &entry.agent, entry.model.as_ref()).is_some()
            {
                continue;
            }
            let model = match entry.model.as_ref() {
                Some(m) => Some(m.clone()),
                None => preferred_strong_reviewer_model(s, &entry.agent),
            };
            return MaoRole {
                agent: entry.agent.clone(),
                model,
                machine: entry.machine.clone(),
            };
        }
    }
    let default_agent = default_reviewer_agent(s, coder_agent);
    let default_model = preferred_strong_reviewer_model(s, &default_agent);
    MaoRole {
        agent: default_agent,
        model: default_model,
        machine: None,
    }
}

pub fn effective_reviewer(s: &UiState, coder_agent: &str) -> MaoRole {
    effective_reviewer_for(s, coder_agent, None)
}

fn catalog_for_agent<'a>(s: &'a UiState, agent_id: &str) -> Option<&'a Arc<CatalogView>> {
    if let Some(view) = s.orchestration.reviewer_catalogs.get(agent_id) {
        return Some(view);
    }
    if s.start_agent == agent_id {
        if let Some(view) = s.start_catalog.as_ref() {
            return Some(view);
        }
    }
    if let Some(info) = s.current() {
        if info.agent_id == agent_id {
            if let Some(view) = s.catalog.as_ref() {
                return Some(view);
            }
        }
    }
    None
}

pub fn ensure_reviewer_catalog(s: &mut UiState, agent_id: &str) {
    if agent_id.is_empty() || catalog_for_agent(s, agent_id).is_some() {
        return;
    }
    if s.orchestration
        .catalog_requests
        .values()
        .any(|existing| existing == agent_id)
    {
        return;
    }
    let request = s.next_token;
    s.next_token += 1;
    s.orchestration
        .catalog_requests
        .insert(request, agent_id.to_string());
    s.send(Command::Compose(ComposeCommand::Catalog {
        request,
        agent: agent_id.to_string(),
        directory: None,
        asid: None,
    }));
}

pub fn on_catalog(s: &mut UiState, request: u64, agent: &str, view: Arc<CatalogView>) {
    let requested = s.orchestration.catalog_requests.remove(&request);
    let key = requested.as_deref().unwrap_or(agent).to_string();
    if !key.is_empty() {
        s.orchestration.reviewer_catalogs.insert(key.clone(), view);
        if s.cfg.ui.mao.reviewer.as_ref().is_some_and(|r| {
            r.agent == key
                && (r.model.is_none()
                    || r.model
                        .as_ref()
                        .is_some_and(|m| !model_in_options(s, &key, &m.model_id)))
        }) {
            if let Some(strong) = preferred_strong_reviewer_model(s, &key) {
                let mut next = s.cfg.ui.mao.clone();
                if let Some(rev) = next.reviewer.as_mut() {
                    rev.model = Some(strong);
                }
                save_mao_prefs(s, next);
            }
        }
    }
}

fn model_in_options(s: &UiState, agent_id: &str, model_id: &str) -> bool {
    let opts = model_options(s, agent_id);
    opts.is_empty() || opts.iter().any(|(_, id, _, _)| id == model_id)
}

fn has_mini_word(hay: &str) -> bool {
    hay.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "mini")
}
