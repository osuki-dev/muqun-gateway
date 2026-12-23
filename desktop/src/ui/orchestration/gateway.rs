//! Gateway dispatch, settings sync and run merging.

use super::*;

pub fn gateway_dispatch_available(s: &UiState) -> bool {
    !s.hub_label.is_empty()
}

fn format_gateway_model_id(model: &ModelRef) -> String {
    if model.provider_id.is_empty() {
        model.model_id.clone()
    } else {
        format!("{}/{}", model.provider_id, model.model_id)
    }
}

pub(super) fn build_role_slice_json(entries: &[MaoRoleConfig]) -> Vec<serde_json::Value> {
    entries
        .iter()
        .filter(|entry| !entry.agent.trim().is_empty())
        .take(12)
        .map(|entry| {
            let mut item = serde_json::json!({ "agent": entry.agent });
            if let Some(m) = entry.model.as_ref() {
                item["model"] = serde_json::json!(format_gateway_model_id(m));
                if let Some(v) = m.variant.as_deref() {
                    item["variant"] = serde_json::json!(v);
                }
            }
            if let Some(machine) = entry.machine.as_deref() {
                item["machine"] = serde_json::json!(machine);
            }
            item
        })
        .collect()
}

/// The inverse of [`build_role_slice_json`]: pool entries off the wire.
pub(super) fn parse_role_slice_json(entries: &[serde_json::Value]) -> Vec<MaoRoleConfig> {
    entries
        .iter()
        .filter_map(|entry| {
            let agent = entry.get("agent")?.as_str()?.trim();
            if agent.is_empty() {
                return None;
            }
            let text = |key: &str| entry.get(key).and_then(|v| v.as_str());
            Some(MaoRoleConfig {
                agent: agent.to_string(),
                model: parse_gateway_model(text("model"), text("variant")),
                machine: text("machine").map(str::to_string),
            })
        })
        .collect()
}

/// This computer, the one Desktop runs on.
pub(super) const THIS_COMPUTER: &str = "local";

/// The computer shown, normalized.
pub(super) fn shown_computer(s: &UiState) -> String {
    crate::config::normalize_active_computer(s.current_computer())
}

/// The gateway whose Shepherd settings `cfg.ui.mao` mirrors: the shown
/// computer's, or this computer's while the shown one's gateway keeps none
/// (an older gateway, which gets this computer's pools with each start).
/// Reads, edits and frames of any other gateway update what is held of it,
/// never what is shown.
pub(super) fn settings_gateway(s: &UiState) -> String {
    let shown = shown_computer(s);
    if s.orchestration.settings_unsupported.contains(&shown) {
        THIS_COMPUTER.to_string()
    } else {
        shown
    }
}

/// Where the Shepherd settings shown come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsSource {
    /// The shown computer's gateway keeps them, at `rev` (0: never set).
    Shown { rev: u64 },
    /// The shown computer's settings are not read yet.
    Reading,
    /// The shown computer's gateway keeps none: this computer's are used.
    ThisComputer,
}

pub(super) fn settings_source(s: &UiState) -> SettingsSource {
    let shown = shown_computer(s);
    if s.orchestration.settings_unsupported.contains(&shown) {
        return SettingsSource::ThisComputer;
    }
    match s.orchestration.settings.get(&shown) {
        Some(gateway) => SettingsSource::Shown { rev: gateway.rev },
        None => SettingsSource::Reading,
    }
}

/// This computer's settings as held: the shown ones while they are its,
/// otherwise the last heard from its gateway.
fn this_computers_fields(s: &UiState) -> Option<SettingsFields> {
    if settings_gateway(s) == THIS_COMPUTER {
        Some(settings_body(&s.cfg.ui.mao))
    } else {
        s.orchestration
            .settings
            .get(THIS_COMPUTER)
            .map(GatewaySettings::shown)
    }
}

/// Whether `fields` are those of a gateway that never had settings.
fn never_set(fields: &SettingsFields) -> bool {
    serde_json::Value::Object(fields.clone())
        == serde_json::json!({"enabled": false, "shepherd_pool": [], "agent_pool": []})
}

/// This computer's settings when they say anything: what another computer
/// that never had settings can take.
pub(super) fn this_computers_settings(s: &UiState) -> Option<SettingsFields> {
    this_computers_fields(s).filter(|fields| !never_set(fields))
}

/// Give the shown computer, which never had settings, this computer's. An
/// entry this computer runs on that computer runs there on itself.
pub(super) fn take_this_computers_settings(s: &mut UiState) {
    let target = shown_computer(s);
    if target == THIS_COMPUTER || settings_source(s) != (SettingsSource::Shown { rev: 0 }) {
        return;
    }
    let Some(mut fields) = this_computers_settings(s) else {
        return;
    };
    let name = s.computer_name(&target);
    for key in ["shepherd_pool", "agent_pool"] {
        if let Some(pool) = fields.get_mut(key).and_then(|v| v.as_array_mut()) {
            for entry in pool.iter_mut().filter_map(|e| e.as_object_mut()) {
                if entry.get("machine").and_then(|m| m.as_str()) == Some(name.as_str()) {
                    entry.remove("machine");
                }
            }
        }
    }
    send_settings_edit(s, &target, fields);
}

/// Another computer is shown: its Shepherd settings show at once when they
/// are held, and are read when they are not.
pub fn on_computer_shown(s: &mut UiState) {
    super::bots::on_computer_shown(s);
    let key = settings_gateway(s);
    show_gateway_settings(s, &key);
    ensure_settings_read(s);
}

/// An `orchestration.settings` frame: taken when it is newer than what is
/// held, from a gateway whose settings were read.
pub fn on_gateway_settings(s: &mut UiState, computer: &str, settings: serde_json::Value) {
    if settings.get("asid").is_some() {
        on_session_switch_frame(s, computer, &settings);
        return;
    }
    let key = crate::config::normalize_active_computer(computer);
    let Some(gateway) = s.orchestration.settings.get_mut(&key) else {
        return;
    };
    if gateway.hear(&settings, false) {
        show_gateway_settings(s, &key);
    }
}

/// Show `computer`'s settings, with the edits it has not answered yet, when
/// they are the ones `cfg.ui.mao` mirrors.
fn show_gateway_settings(s: &mut UiState, computer: &str) {
    if computer != settings_gateway(s) {
        return;
    }
    let Some(target) = s
        .orchestration
        .settings
        .get(computer)
        .map(GatewaySettings::shown)
    else {
        return;
    };
    let shown = settings_body(&s.cfg.ui.mao);
    let mut next = s.cfg.ui.mao.clone();
    if let Some(enabled) = target.get("enabled").and_then(|v| v.as_bool()) {
        next.enabled = enabled;
    }
    for (key, pool) in [
        ("shepherd_pool", &mut next.shepherd_pool),
        ("agent_pool", &mut next.agent_pool),
    ] {
        // Entries the wire cannot carry (an agent not picked yet) stay
        // while the pool is otherwise the same.
        if let Some(entries) = target.get(key).and_then(|v| v.as_array()) {
            if shown.get(key) != target.get(key) {
                *pool = parse_role_slice_json(entries);
            }
        }
    }
    if next != s.cfg.ui.mao {
        store_mao_prefs(s, next);
    }
}

/// Read the Shepherd settings of this computer or the shown one when its
/// gateway (re)connects or resyncs; no other gateway's are read.
fn request_settings_read(s: &mut UiState, computer: &str) {
    let key = crate::config::normalize_active_computer(computer);
    if key == THIS_COMPUTER || key == shown_computer(s) {
        send_settings(
            s,
            &key,
            SettingsTicket::Read,
            crate::hub::OrchestrationRequest::SettingsRead,
        );
    }
}

/// Make sure the settings of this computer and of the shown one are read or
/// on their way (at app start, on a switch, and for an edit made before they
/// were read).
pub fn ensure_settings_read(s: &mut UiState) {
    for key in [THIS_COMPUTER.to_string(), shown_computer(s)] {
        let held = s.orchestration.settings.contains_key(&key)
            || s.orchestration.settings_unsupported.contains(&key);
        let reading = s
            .orchestration
            .settings_tickets
            .values()
            .any(|(computer, kind)| *computer == key && matches!(kind, SettingsTicket::Read));
        if !held && !reading {
            request_settings_read(s, &key);
        }
    }
}

/// The answer to the settings request sent with `number`.
fn on_settings_answer(
    s: &mut UiState,
    computer: &str,
    number: u64,
    ticket: SettingsTicket,
    result: Result<serde_json::Value, crate::hub::OrchestrationError>,
) {
    let key = crate::config::normalize_active_computer(computer);
    match (ticket, result) {
        (SettingsTicket::Read, Ok(settings)) => {
            let local = settings_body(&s.cfg.ui.mao);
            // Whether `cfg.ui.mao` mirrors this gateway once it is known to
            // keep settings.
            let mirrored = {
                let shown = shown_computer(s);
                key == shown
                    || (key == THIS_COMPUTER
                        && s.orchestration.settings_unsupported.contains(&shown))
            };
            let gateway = s.orchestration.settings.entry(key.clone()).or_default();
            // Requests are ordered, revisions are not: a read sent before
            // the latest write answer taken knows less than it. A read sent
            // later is applied even with a lower `rev`, which is how a reset
            // gateway database takes effect.
            if number < gateway.written_by || !gateway.hear(&settings, true) {
                return;
            }
            s.orchestration.settings_unsupported.remove(&key);
            let mut unread = s
                .orchestration
                .settings_unread
                .remove(&key)
                .unwrap_or_default();
            if key == THIS_COMPUTER
                && mirrored
                && gateway.rev == 0
                && gateway.writing.is_none()
                && !never_set(&local)
            {
                // This computer's gateway, never having had settings, takes
                // the ones Desktop kept, edits made before the read included.
                write_settings(s, &key, local);
                return;
            }
            // Edits made before the read go out on the revision just heard.
            unread.retain(|k, v| gateway.fields.get(k) != Some(v));
            if unread.is_empty() {
                show_gateway_settings(s, &key);
            } else {
                send_settings_edit(s, &key, unread);
            }
        }
        (SettingsTicket::Read, Err(err)) => {
            // The edits made before the read stay shown values.
            s.orchestration.settings_unread.remove(&key);
            // A gateway without the settings gets this computer's pools in
            // each start, and shows them.
            if err.unsupported {
                s.orchestration.settings.remove(&key);
                s.orchestration.settings_unsupported.insert(key.clone());
                if key == shown_computer(s) && key != THIS_COMPUTER {
                    show_gateway_settings(s, THIS_COMPUTER);
                    ensure_settings_read(s);
                }
            }
        }
        (SettingsTicket::Write, Ok(answer)) => {
            let Some(gateway) = s.orchestration.settings.get_mut(&key) else {
                return;
            };
            gateway.writing = None;
            gateway.written_by = number;
            if let Some(stored) = answer.get("conflict") {
                // Another client wrote first: its settings stand, also
                // at a lower `rev` (the gateway's state was reset).
                gateway.held.clear();
                gateway.hear(stored, true);
                show_gateway_settings(s, &key);
                s.notify(
                    ToastLevel::Warning,
                    tr(
                        s.cfg.general.language,
                        "Shepherd settings were changed on another device",
                    ),
                    None,
                );
                return;
            }
            gateway.hear(&answer, false);
            let mut next = std::mem::take(&mut gateway.held);
            next.retain(|k, v| gateway.fields.get(k) != Some(v));
            if next.is_empty() {
                show_gateway_settings(s, &key);
            } else {
                write_settings(s, &key, next);
            }
        }
        (SettingsTicket::Write, Err(err)) => {
            if let Some(gateway) = s.orchestration.settings.get_mut(&key) {
                gateway.writing = None;
                gateway.held.clear();
                // This computer's gateway, never having had settings, keeps
                // Desktop's: the next connect offers them again. Any other
                // goes back to what it holds.
                if gateway.rev > 0 || key != THIS_COMPUTER {
                    show_gateway_settings(s, &key);
                }
            }
            s.notify(
                ToastLevel::Error,
                tr(s.cfg.general.language, "Could not save"),
                Some(err.message),
            );
        }
    }
}

/// This computer's Shepherd and Bot pools, for a start on a gateway that
/// keeps no settings of its own.
fn this_computers_pools(s: &UiState) -> (serde_json::Value, serde_json::Value) {
    let mut fields = this_computers_fields(s).unwrap_or_else(|| settings_body(&s.cfg.ui.mao));
    let mut pool = |key: &str| fields.remove(key).unwrap_or_else(|| serde_json::json!([]));
    (pool("shepherd_pool"), pool("agent_pool"))
}

pub(super) fn first_healthy_shepherd_entry(s: &UiState) -> Option<MaoRoleConfig> {
    s.cfg
        .ui
        .mao
        .shepherd_pool
        .iter()
        .find(|entry| {
            !entry.agent.trim().is_empty()
                && s.agents.iter().any(|a| {
                    a.id.eq_ignore_ascii_case(&entry.agent) && Standing::of(a) == Standing::Usable
                })
                && agent_limits_exhausted(s, &entry.agent, entry.model.as_ref()).is_none()
        })
        .cloned()
}

pub(in crate::ui) fn shepherd_model_for_agent<'a>(
    s: &'a UiState,
    agent_id: &str,
) -> Option<&'a ModelRef> {
    s.cfg
        .ui
        .mao
        .shepherd_pool
        .iter()
        .find(|entry| {
            entry.agent.eq_ignore_ascii_case(agent_id)
                && agent_limits_exhausted(s, &entry.agent, entry.model.as_ref()).is_none()
        })
        .and_then(|entry| entry.model.as_ref())
}

pub(in crate::ui) fn is_start_candidate_exhausted(
    s: &UiState,
    coder_agent: &str,
    coder_model: Option<&ModelRef>,
) -> bool {
    agent_limits_exhausted(s, coder_agent, coder_model).is_some()
}

pub(in crate::ui) fn resolve_shepherd_lead_for_new_start(
    s: &UiState,
    coder_agent: &str,
    coder_model: Option<&ModelRef>,
) -> Option<MaoRoleConfig> {
    if s.cfg.ui.mao.shepherd_pool.is_empty() {
        return None;
    }
    // If the user's currently selected composer agent/model/effort is already in
    // `shepherd_pool` and is healthy, keep their exact selection.
    let current_in_shepherd_pool = s.cfg.ui.mao.shepherd_pool.iter().any(|entry| {
        entry.agent.eq_ignore_ascii_case(coder_agent)
            && match (&entry.model, coder_model) {
                (Some(em), Some(cm)) => {
                    em.model_id.eq_ignore_ascii_case(&cm.model_id) && em.variant == cm.variant
                }
                (None, _) => true,
                _ => false,
            }
    });
    if current_in_shepherd_pool && agent_limits_exhausted(s, coder_agent, coder_model).is_none() {
        return None;
    }
    first_healthy_shepherd_entry(s)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn dispatch_gateway_start(
    s: &mut UiState,
    pending_or_asid: &str,
    token: u64,
    prompt: &str,
    cwd: &str,
    coder_agent: &str,
    coder_model: Option<&ModelRef>,
    coder_mode: Option<&str>,
    existing_asid: Option<&str>,
    attachments: &[String],
) -> bool {
    dispatch_gateway_start_with_computers(
        s,
        pending_or_asid,
        token,
        prompt,
        cwd,
        coder_agent,
        coder_model,
        coder_mode,
        existing_asid,
        attachments,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_gateway_start_with_computers(
    s: &mut UiState,
    pending_or_asid: &str,
    token: u64,
    prompt: &str,
    cwd: &str,
    coder_agent: &str,
    coder_model: Option<&ModelRef>,
    coder_mode: Option<&str>,
    existing_asid: Option<&str>,
    attachments: &[String],
    computer_ids: &[String],
) -> bool {
    let message = ShepherdMessage::new(
        token,
        prompt.to_string(),
        attachments.to_vec(),
        computer_ids.to_vec(),
        None,
    );
    send_start(
        s,
        StartTarget {
            pending: pending_or_asid.to_string(),
            cwd: cwd.to_string(),
            agent: coder_agent.to_string(),
            model: coder_model.cloned(),
            mode: coder_mode.map(str::to_string),
            asid: existing_asid.map(str::to_string),
            computer: None,
            explicit_lead: existing_asid.is_none() && coder_model.is_some(),
        },
        message,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_gateway_start_from_home(
    s: &mut UiState,
    pending_asid: &str,
    token: u64,
    prompt: &str,
    cwd: &str,
    coder_agent: &str,
    coder_model: Option<&ModelRef>,
    coder_mode: Option<&str>,
    attachments: &[String],
    computer_ids: &[String],
    explicit_lead: bool,
) -> bool {
    let message = ShepherdMessage::new(
        token,
        prompt.to_string(),
        attachments.to_vec(),
        computer_ids.to_vec(),
        None,
    );
    send_start(
        s,
        StartTarget {
            pending: pending_asid.to_string(),
            cwd: cwd.to_string(),
            agent: coder_agent.to_string(),
            model: coder_model.cloned(),
            mode: coder_mode.map(str::to_string),
            asid: None,
            computer: None,
            explicit_lead,
        },
        message,
    )
}

/// How long a message waits for its gateway's answer (or, before that, for
/// its computer to report what its gateway offers) before it shows as
/// failed, with Retry.
const MESSAGE_ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// A message typed in a Shepherd composer, on its way to the gateway.
#[derive(Debug, Clone)]
pub struct ShepherdMessage {
    pub token: u64,
    pub text: String,
    pub attachments: Vec<String>,
    pub computer_ids: Vec<String>,
    /// The `delivery` the ordinary prompt would carry (`queue` when asked).
    pub delivery: Option<String>,
    /// One per message, kept across retries and resends, so that the
    /// gateway takes the message once.
    pub client_ref: String,
}

impl ShepherdMessage {
    pub fn new(
        token: u64,
        text: String,
        attachments: Vec<String>,
        computer_ids: Vec<String>,
        delivery: Option<String>,
    ) -> Self {
        Self {
            token,
            text,
            attachments,
            computer_ids,
            delivery,
            client_ref: format!("desktop-{token}-{}", now_ms()),
        }
    }

    /// Whether the requirement route carries all of it (it takes the text
    /// only).
    fn fits_a_requirement(&self) -> bool {
        self.attachments.is_empty() && self.computer_ids.is_empty() && self.delivery.is_none()
    }
}

/// Where a start goes and what it starts from.
#[derive(Debug, Clone)]
struct StartTarget {
    /// The session the answer is matched back to (`new-…` for a new one).
    pending: String,
    cwd: String,
    agent: String,
    model: Option<ModelRef>,
    mode: Option<String>,
    /// The session the message was typed in, if it exists already.
    asid: Option<String>,
    /// The computer a held start was typed for; else that of `asid`, or
    /// the one shown.
    computer: Option<String>,
    /// True when the user explicitly chose the agent, model, or effort on Home.
    explicit_lead: bool,
}

/// How a message request was routed, so that it can go again exactly as it
/// went: the gateway takes a `client_ref` once per route.
#[derive(Debug, Clone)]
enum Route {
    /// A requirement of `run`, typed in `asid`.
    Requirement { asid: String, run: String },
    /// A start, answered back to `pending` (`new-…` from Home).
    Start { pending: String, target: Target },
}

impl Route {
    /// The session the message was typed in; `None` for a start from Home.
    fn session(&self) -> Option<&str> {
        match self {
            Route::Requirement { asid, .. } => Some(asid),
            Route::Start {
                target: Target::Session(asid),
                ..
            } => Some(&asid.0),
            Route::Start { .. } => None,
        }
    }
}

/// A message request sent and not answered yet.
#[derive(Debug)]
struct Outgoing {
    computer: String,
    request: crate::hub::OrchestrationRequest,
    route: Route,
    message: ShepherdMessage,
    sent: std::time::Instant,
    /// No answer came in time and it shows as failed; a late answer is
    /// still taken.
    expired: bool,
}

/// A message held until its computer reports what its gateway offers: the
/// route is the gateway's, and is not guessed meanwhile.
#[derive(Debug)]
struct Held {
    computer: String,
    since: std::time::Instant,
    what: HeldMessage,
}

#[derive(Debug)]
enum HeldMessage {
    /// Typed in session `asid`.
    Session {
        asid: String,
        message: ShepherdMessage,
    },
    Start {
        start: StartTarget,
        message: ShepherdMessage,
    },
}

/// A failed message of a session, kept for Retry.
#[derive(Debug)]
enum Failed {
    /// Unanswered in time; its request waits, by ticket, for a late answer.
    Expired { ticket: u64 },
    /// It may have been taken: Retry sends the same request again.
    Sent(Box<Outgoing>),
    /// Never sent, or refused outright: Retry routes it anew.
    Unsent { message: ShepherdMessage },
}

/// A start from Home that may have been taken. Its text went back into the
/// Home composer; starting it again there, unchanged, repeats this request.
#[derive(Debug)]
struct HomeFailed {
    computer: String,
    request: crate::hub::OrchestrationRequest,
    /// What it was started from: folder, agent, model and mode.
    target: Target,
    message: ShepherdMessage,
    /// The request's ticket while a late answer may still come.
    ticket: Option<u64>,
}

impl HomeFailed {
    fn of(out: &Outgoing, ticket: Option<u64>) -> Option<Self> {
        let Route::Start { target, .. } = &out.route else {
            return None;
        };
        Some(Self {
            computer: out.computer.clone(),
            request: out.request.clone(),
            target: target.clone(),
            message: out.message.clone(),
            ticket,
        })
    }

    /// Whether starting `message` from `target` on `computer` is this
    /// start again.
    fn is_again(&self, computer: &str, target: &Target, message: &ShepherdMessage) -> bool {
        let (
            Target::New {
                agent,
                cwd,
                model,
                mode,
                ..
            },
            Target::New {
                agent: a,
                cwd: c,
                model: m,
                mode: o,
                ..
            },
        ) = (&self.target, target)
        else {
            return false;
        };
        self.computer == computer
            && self.message.text == message.text
            && self.message.attachments == message.attachments
            && self.message.computer_ids == message.computer_ids
            && (agent, cwd, model, mode) == (a, c, m, o)
    }
}

/// A switch request the intake is waiting on.
#[derive(Debug)]
enum IntakeTicket {
    SwitchRead {
        computer: String,
        asid: String,
    },
    SwitchWrite {
        computer: String,
        asid: String,
        enabled: bool,
        /// Changed here just now: a failure is shown. A change sent again
        /// at a connect fails quietly and waits for the next one.
        announce: bool,
    },
}

/// What this Desktop knows of each gateway's intake and per-session
/// switch, and the intake requests in flight. A gateway's capability report
/// (at each connect) replaces what is known of it; until a computer has
/// reported, its messages wait.
#[derive(Debug, Default)]
pub struct Intake {
    /// Computers whose gateway reported its capabilities.
    reported: HashSet<String>,
    /// The connect each computer's latest report came from.
    connections: HashMap<String, u64>,
    /// Computers whose gateway routes messages itself
    /// (`agent_orchestration_intake_v1`): it picks the Lead and the mode.
    routing: HashSet<String>,
    /// Computers whose gateway keeps the per-session switch
    /// (`agent_orchestration_session_switch_v1`).
    switches: HashSet<String>,
    /// Computers whose gateway supports persistent resident Bot sessions
    /// (`agent_orchestration_bot_sessions_v1`).
    bot_sessions: HashSet<String>,
    /// Computers whose gateway does not start runs at all: messages there
    /// go as typed until it reports again.
    no_orchestration: HashSet<String>,
    /// Runs (computer, id) whose gateway had no requirement route for
    /// them: messages there start work, until it reports again.
    no_requirement: HashSet<(String, String)>,
    /// Switch reads sent since each computer last connected.
    switch_reads: HashSet<(String, String)>,
    /// The session whose switch read the poll already made sure of.
    selected_read: Option<String>,
    tickets: HashMap<u64, IntakeTicket>,
    /// Message requests in flight, by ticket.
    outgoing: HashMap<u64, Outgoing>,
    /// Messages waiting for their computer's report, by echo token.
    held: HashMap<u64, Held>,
    /// Failed messages of sessions, by echo token, with their session.
    failed: HashMap<u64, (String, Failed)>,
    home_failed: Option<HomeFailed>,
}

const CAPABILITY_INTAKE: &str = "agent_orchestration_intake_v1";
const CAPABILITY_SWITCH: &str = "agent_orchestration_session_switch_v1";

/// `computer`'s gateway reported what it offers at its connect
/// `connection`. A report from a new connect replaces what was known of
/// it: messages it never answered go again, the session switches are read
/// again, and messages held for it go. The same report heard again (a new
/// subscription to that computer) changes nothing.
pub fn note_gateway_capabilities(
    s: &mut UiState,
    computer: &str,
    connection: u64,
    capabilities: &[String],
) {
    let key = crate::config::normalize_active_computer(computer);
    let has = |name: &str| capabilities.iter().any(|c| c == name);
    let intake = &mut s.orchestration.intake;
    if intake.connections.insert(key.clone(), connection) == Some(connection) {
        return;
    }
    intake.reported.insert(key.clone());
    intake.no_orchestration.remove(&key);
    intake.no_requirement.retain(|(c, _)| *c != key);
    for (known, name) in [
        (&mut intake.routing, CAPABILITY_INTAKE),
        (&mut intake.switches, CAPABILITY_SWITCH),
        (
            &mut intake.bot_sessions,
            crate::hub::BOT_SESSIONS_CAPABILITY,
        ),
    ] {
        if has(name) {
            known.insert(key.clone());
        } else {
            known.remove(&key);
        }
    }
    if !has(CAPABILITY_SWITCH) {
        drop_unsent_switches(s, &key);
    }
    read_session_switches(s, &key, true);
    resend_unanswered(s, &key);
    release_held(s, &key);
}

/// Whether `computer`'s gateway has reported its capabilities and lacks
/// persistent resident Bot sessions (`agent_orchestration_bot_sessions_v1`).
pub(crate) fn gateway_lacks_bot_sessions(s: &UiState, computer: &str) -> bool {
    let key = crate::config::normalize_active_computer(computer);
    s.orchestration.intake.reported.contains(&key)
        && !s.orchestration.intake.bot_sessions.contains(&key)
}

/// Whether `computer`'s gateway is known to route messages itself.
fn gateway_routes(s: &UiState, computer: &str) -> bool {
    s.orchestration
        .intake
        .routing
        .contains(&crate::config::normalize_active_computer(computer))
}

fn reported(s: &UiState, computer: &str) -> bool {
    s.orchestration.intake.reported.contains(computer)
}

/// Whether `computer`'s gateway said it keeps the switch.
fn may_keep_switches(s: &UiState, computer: &str) -> bool {
    s.orchestration.intake.switches.contains(computer)
}

/// The computer `asid` lives on, when it is known.
fn session_computer(s: &UiState, asid: &str) -> Option<String> {
    s.computer_of_session(asid)
        .map(|c| crate::config::normalize_active_computer(&c))
        .filter(|c| !c.is_empty() && c != "all")
}

fn next_ticket(s: &mut UiState) -> u64 {
    let ticket = s.next_token;
    s.next_token += 1;
    ticket
}

/// Ordinary follow-ups while a run or turn is active use the agent's prompt
/// path, including a busy Lead. Orchestration commands must not gate chat
/// delivery or send a second copy. Idle turns go to the gateway without any
/// client-side prompt parsing; explicit run actions and retries keep their
/// recorded routing and request identity.
pub fn submit_shepherd_message(
    s: &mut UiState,
    asid: &str,
    message: ShepherdMessage,
    busy: bool,
) -> bool {
    if busy
        || s.orchestration.runs.iter().any(|run| {
            run.coder_asid == asid
                && !matches!(
                    run.phase,
                    MaoPhase::Approved { .. } | MaoPhase::Failed { .. } | MaoPhase::Cancelled
                )
        })
    {
        return false;
    }
    submit(s, asid, message, busy, false)
}

pub(super) fn submit(
    s: &mut UiState,
    asid: &str,
    message: ShepherdMessage,
    busy: bool,
    retry: bool,
) -> bool {
    if !plugin_enabled(s) || !gateway_dispatch_available(s) {
        return false;
    }
    let computer = session_computer(s, asid)
        .unwrap_or_else(|| crate::config::normalize_active_computer(s.current_computer()));
    if computer.is_empty() || computer == "all" {
        return false;
    }
    if !reported(s, &computer) {
        hold(
            s,
            computer,
            HeldMessage::Session {
                asid: asid.to_string(),
                message,
            },
        );
        return true;
    }
    if s.orchestration.intake.no_orchestration.contains(&computer) {
        return false;
    }
    if message.fits_a_requirement() {
        // A run offers `requirement` while it has not finished, on a gateway
        // that has the route; a run read before that is judged by its phase.
        let intake = &s.orchestration.intake;
        let run = s
            .orchestration
            .runs
            .iter()
            .rev()
            .find(|r| {
                r.coder_asid == asid
                    && r.id.starts_with("o_")
                    && !intake.no_requirement.contains(&(
                        crate::config::normalize_active_computer(&r.computer),
                        r.id.clone(),
                    ))
                    && match &r.attention {
                        Some(attention) => attention.actions.iter().any(|a| a == "requirement"),
                        None => {
                            gateway_routes(s, &r.computer)
                                && !matches!(
                                    r.phase,
                                    MaoPhase::Approved { .. }
                                        | MaoPhase::Failed { .. }
                                        | MaoPhase::Cancelled
                                )
                        }
                    }
            })
            .map(|r| (r.id.clone(), r.computer.clone()));
        if let Some((run, run_computer)) = run {
            let run_computer = crate::config::normalize_active_computer(&run_computer);
            send_requirement(s, run_computer, run, asid, message);
            return true;
        }
    }
    // An older gateway starts a run whatever the message; while the session
    // is busy the message goes to the agent as typed, as before. A retry
    // always goes to the gateway.
    if busy && !retry && !gateway_routes(s, &computer) {
        return false;
    }
    start_in_session(s, asid, message)
}

fn hold(s: &mut UiState, computer: String, what: HeldMessage) {
    let token = match &what {
        HeldMessage::Session { message, .. } | HeldMessage::Start { message, .. } => message.token,
    };
    s.orchestration.intake.held.insert(
        token,
        Held {
            computer,
            since: std::time::Instant::now(),
            what,
        },
    );
}

/// `computer` reported: the messages held for it go now, routed as its
/// gateway allows.
fn release_held(s: &mut UiState, computer: &str) {
    let mut tokens: Vec<u64> = s
        .orchestration
        .intake
        .held
        .iter()
        .filter(|(_, h)| h.computer == computer)
        .map(|(token, _)| *token)
        .collect();
    tokens.sort_unstable();
    for token in tokens {
        let Some(held) = s.orchestration.intake.held.remove(&token) else {
            continue;
        };
        match held.what {
            HeldMessage::Session { asid, message } => {
                let busy = s.session_busy(&asid);
                let as_typed = message.clone();
                // An older gateway (or none) takes it as typed, as before.
                if !submit(s, &asid, message, busy, false) {
                    send_plain(s, Target::Session(AgentSessionId(asid)), as_typed);
                }
            }
            HeldMessage::Start { start, message } => {
                let pending = start.pending.clone();
                let asid = start.asid.clone();
                let unsent = message.clone();
                if !send_start(s, start, message) {
                    match asid {
                        Some(asid) => fail_unsent(s, &asid, unsent, None),
                        None => fail_home_start(s, &pending, token, None, None),
                    }
                }
            }
        }
    }
}

fn send_requirement(
    s: &mut UiState,
    computer: String,
    run: String,
    asid: &str,
    message: ShepherdMessage,
) {
    let body = serde_json::json!({"text": message.text, "client_ref": message.client_ref});
    let request = crate::hub::OrchestrationRequest::Call {
        method: crate::hub::CallMethod::Post,
        path: format!("{run}/requirement"),
        body: Some(body),
    };
    let route = Route::Requirement {
        asid: asid.to_string(),
        run,
    };
    dispatch(s, computer, request, route, message);
}

/// Send a request that carries a typed message, kept until it is answered.
fn dispatch(
    s: &mut UiState,
    computer: String,
    request: crate::hub::OrchestrationRequest,
    route: Route,
    message: ShepherdMessage,
) {
    let ticket = next_ticket(s);
    if let Route::Start { pending, .. } = &route {
        s.orchestration
            .gateway_start_tokens
            .insert(ticket, (pending.clone(), message.token));
        s.orchestration.enabled_sessions.insert(pending.clone());
    }
    s.orchestration.intake.outgoing.insert(
        ticket,
        Outgoing {
            computer: computer.clone(),
            request: request.clone(),
            route,
            message,
            sent: std::time::Instant::now(),
            expired: false,
        },
    );
    s.send(Command::Orchestration {
        computer,
        ticket,
        request,
    });
}

/// Send again, once, under a new ticket, the messages `computer` had not
/// answered when it connected anew. A late answer to the old ticket is only
/// merged as a run view.
fn resend_unanswered(s: &mut UiState, computer: &str) {
    let mut stale: Vec<u64> = s
        .orchestration
        .intake
        .outgoing
        .iter()
        .filter(|(_, o)| o.computer == computer && !o.expired)
        .map(|(ticket, _)| *ticket)
        .collect();
    stale.sort_unstable();
    for old in stale {
        let Some(gone) = s.orchestration.intake.outgoing.remove(&old) else {
            continue;
        };
        s.orchestration.gateway_start_tokens.remove(&old);
        dispatch(s, gone.computer, gone.request, gone.route, gone.message);
    }
}

/// Before each frame: a message whose gateway has not answered within
/// [`MESSAGE_ANSWER_WAIT`] shows as failed, with Retry.
pub fn poll_unanswered(s: &mut UiState, tx: &mut Tx) {
    if let Some(wait) = expire_unanswered(s, std::time::Instant::now()) {
        tx.wake_after(wait);
    }
}

/// Fail the messages unanswered (or held) for [`MESSAGE_ANSWER_WAIT`] at
/// `now`; how long until the next one is due.
pub(super) fn expire_unanswered(
    s: &mut UiState,
    now: std::time::Instant,
) -> Option<std::time::Duration> {
    let mut next: Option<std::time::Duration> = None;
    let mut due = |since: std::time::Instant| {
        let age = now.saturating_duration_since(since);
        if age >= MESSAGE_ANSWER_WAIT {
            return true;
        }
        let left = MESSAGE_ANSWER_WAIT - age;
        next = Some(next.map_or(left, |n| n.min(left)));
        false
    };
    let intake = &s.orchestration.intake;
    let mut sent: Vec<u64> = intake
        .outgoing
        .iter()
        .filter(|(_, o)| !o.expired && due(o.sent))
        .map(|(ticket, _)| *ticket)
        .collect();
    let mut held: Vec<u64> = intake
        .held
        .iter()
        .filter(|(_, h)| due(h.since))
        .map(|(token, _)| *token)
        .collect();
    sent.sort_unstable();
    held.sort_unstable();
    let no_answer = || Some("No answer from the computer".to_string());
    for ticket in sent {
        let Some(out) = s.orchestration.intake.outgoing.get_mut(&ticket) else {
            continue;
        };
        out.expired = true;
        let token = out.message.token;
        let failed = match (&out.route, out.route.session()) {
            (_, Some(asid)) => Err(asid.to_string()),
            (Route::Start { pending, .. }, None) => {
                Ok((pending.clone(), HomeFailed::of(out, Some(ticket))))
            }
            (Route::Requirement { .. }, None) => continue,
        };
        match failed {
            Err(asid) => {
                s.echo_submitted(token, false);
                keep_failed(s, token, &asid, Failed::Expired { ticket });
                notify_unsent(s, no_answer());
            }
            Ok((pending, stash)) => fail_home_start(s, &pending, token, stash, no_answer()),
        }
    }
    for token in held {
        let Some(held) = s.orchestration.intake.held.remove(&token) else {
            continue;
        };
        let detail = Some("The computer is not connected".to_string());
        match held.what {
            HeldMessage::Session { asid, message }
            | HeldMessage::Start {
                start: StartTarget {
                    asid: Some(asid), ..
                },
                message,
            } => fail_unsent(s, &asid, message, detail),
            HeldMessage::Start { start, .. } => {
                fail_home_start(s, &start.pending, token, None, detail)
            }
        }
    }
    next
}

/// Keep a failed message of `asid` for Retry, under its echo's token.
fn keep_failed(s: &mut UiState, token: u64, asid: &str, failed: Failed) {
    let kept = &mut s.orchestration.intake.failed;
    if kept.len() >= 256 {
        if let Some(&oldest) = kept.keys().min() {
            kept.remove(&oldest);
        }
    }
    kept.insert(token, (asid.to_string(), failed));
}

fn notify_unsent(s: &mut UiState, detail: Option<String>) {
    s.notify(
        ToastLevel::Error,
        tr(s.cfg.general.language, "Could not send the message"),
        detail,
    );
}

/// A message of `asid` that never reached a gateway (or was refused
/// outright) shows as failed; Retry routes it anew.
fn fail_unsent(s: &mut UiState, asid: &str, message: ShepherdMessage, detail: Option<String>) {
    let token = message.token;
    s.echo_submitted(token, false);
    keep_failed(s, token, asid, Failed::Unsent { message });
    notify_unsent(s, detail);
}

/// A start from Home failed: its text goes back into the Home composer of
/// its computer, and the placeholder session goes. `stash` is the request
/// as sent, repeated when the same text is started again.
fn fail_home_start(
    s: &mut UiState,
    pending: &str,
    token: u64,
    stash: Option<HomeFailed>,
    detail: Option<String>,
) {
    s.echo_submitted(token, false);
    let ours = |p: &Option<(String, u64)>| p.as_ref().is_some_and(|(_, t)| *t == token);
    if ours(&s.pending_start) {
        s.cleanup_pending_start();
    } else {
        // Another computer is shown: the text goes back where it was typed.
        let current = s.current_computer().to_string();
        match s
            .computer_data
            .iter_mut()
            .find(|(computer, data)| **computer != current && ours(&data.pending_start))
        {
            Some((_, data)) => {
                let text = drop_placeholder(data, pending)
                    .and_then(|echoes| echoes.into_iter().next())
                    .map(|echo| echo.text);
                if let Some(text) = text {
                    if data
                        .start_draft
                        .as_ref()
                        .is_none_or(|d| d.text.trim().is_empty())
                    {
                        data.start_draft = Some(rune::TextEdit::new(text));
                    }
                }
            }
            None => s.sessions.retain(|item| item.asid.0 != pending),
        }
    }
    if stash.is_some() {
        s.orchestration.intake.home_failed = stash;
    }
    s.notify(
        ToastLevel::Error,
        tr(s.cfg.general.language, "Failed to start orchestration"),
        detail,
    );
}

/// Take the placeholder `pending` of a Home start out of a computer that
/// is not shown; its echoes come back.
fn drop_placeholder(
    data: &mut crate::ui::ComputerData,
    pending: &str,
) -> Option<Vec<crate::ui::echo::Echo>> {
    if data
        .pending_start
        .as_ref()
        .is_some_and(|(p, _)| p == pending)
    {
        data.pending_start = None;
    }
    data.sessions.retain(|item| item.asid.0 != pending);
    data.timelines.remove(pending);
    for tile in data
        .tiles
        .iter_mut()
        .filter(|t| t.asid.as_deref() == Some(pending))
    {
        tile.asid = None;
        tile.content = crate::ui::TileContent::Empty;
    }
    if data.selected.as_deref() == Some(pending) {
        data.selected = None;
        data.mode = Mode::Home;
    }
    data.echoes.remove(pending)
}

/// The stored data of `computer` when it is not the one shown.
fn stored_computer<'a>(
    s: &'a mut UiState,
    computer: &str,
) -> Option<&'a mut crate::ui::ComputerData> {
    let key = crate::config::normalize_active_computer(computer);
    if key == crate::config::normalize_active_computer(s.current_computer()) {
        return None;
    }
    s.computer_data
        .iter_mut()
        .find(|(k, _)| crate::config::normalize_active_computer(k) == key)
        .map(|(_, data)| data)
}

/// Retry of the failed echo `token` in `asid`, now sent as `next`. A
/// message that may have been taken goes again as the same request (same
/// route, same `client_ref`); one that was never sent or was refused
/// outright is routed anew. `false` when it is no Shepherd message, or no
/// gateway takes it now.
pub(in crate::ui) fn retry_shepherd_message(
    s: &mut UiState,
    asid: &str,
    token: u64,
    next: u64,
) -> bool {
    let intake = &mut s.orchestration.intake;
    if intake
        .failed
        .get(&token)
        .is_none_or(|(owner, _)| owner != asid)
    {
        return false;
    }
    let Some((_, failed)) = intake.failed.remove(&token) else {
        return false;
    };
    let out = match failed {
        Failed::Expired { ticket } => {
            s.orchestration.gateway_start_tokens.remove(&ticket);
            let Some(out) = s.orchestration.intake.outgoing.remove(&ticket) else {
                return false;
            };
            out
        }
        Failed::Sent(out) => *out,
        Failed::Unsent { mut message } => {
            message.token = next;
            let busy = s.session_busy(asid);
            return submit(s, asid, message, busy, true);
        }
    };
    let message = ShepherdMessage {
        token: next,
        ..out.message
    };
    dispatch(s, out.computer, out.request, out.route, message);
    true
}

/// Start work from a message typed in the existing session `asid`.
fn start_in_session(s: &mut UiState, asid: &str, message: ShepherdMessage) -> bool {
    let info = s.session_by_id(asid).cloned();
    let start = StartTarget {
        pending: asid.to_string(),
        cwd: info
            .as_ref()
            .and_then(|i| i.directory.clone())
            .unwrap_or_default(),
        agent: info
            .as_ref()
            .map(|i| i.agent_id.clone())
            .unwrap_or_else(|| s.start_agent.clone()),
        model: info.as_ref().and_then(|i| i.model.clone()),
        mode: info.as_ref().and_then(|i| i.mode.clone()),
        asid: Some(asid.to_string()),
        computer: None,
        explicit_lead: false,
    };
    send_start(s, start, message)
}

/// The Reviewer an older gateway is told to use.
fn build_reviewer_spec_json(s: &UiState, reviewer: &MaoRole) -> serde_json::Value {
    let (resolved_rev_model, _) = resolved_reviewer_model(s, reviewer);
    let dispatch_rev_model = reviewer.model.as_ref().or(resolved_rev_model.as_ref());
    let mut rev_obj = serde_json::json!({
        "agent": reviewer.agent,
    });
    if let Some(m) = dispatch_rev_model {
        rev_obj["model"] = serde_json::json!(format_gateway_model_id(m));
        if let Some(v) = m.variant.as_deref() {
            rev_obj["variant"] = serde_json::json!(v);
        }
    }
    if let Some(machine) = reviewer.machine.as_deref() {
        rev_obj["machine"] = serde_json::json!(machine);
    }
    rev_obj
}

fn send_start(s: &mut UiState, start: StartTarget, mut message: ShepherdMessage) -> bool {
    if !plugin_enabled(s) || !gateway_dispatch_available(s) {
        return false;
    }
    // A start goes to the computer of the session it was typed in.
    let computer = start
        .computer
        .clone()
        .or_else(|| {
            start
                .asid
                .as_deref()
                .and_then(|asid| session_computer(s, asid))
        })
        .unwrap_or_else(|| s.current_computer().to_string());
    if computer.is_empty() || computer == "all" {
        return false;
    }
    let computer = crate::config::normalize_active_computer(&computer);
    let trimmed_cwd = start.cwd.trim().to_string();
    if trimmed_cwd.is_empty() {
        return false;
    }
    if !reported(s, &computer) {
        let start = StartTarget {
            computer: Some(computer.clone()),
            ..start
        };
        hold(s, computer, HeldMessage::Start { start, message });
        return true;
    }
    let target = match start.asid.as_deref() {
        Some(asid) => Target::Session(AgentSessionId(asid.to_string())),
        None => Target::New {
            agent: start.agent.clone(),
            cwd: PathBuf::from(&trimmed_cwd),
            model: start.model.clone(),
            mode: start.mode.clone(),
            worktree: false,
        },
    };
    // The same start made again from Home after a failure is the same
    // message: it goes as the same request.
    let again = match start.asid {
        None => s
            .orchestration
            .intake
            .home_failed
            .take_if(|f| f.is_again(&computer, &target, &message)),
        Some(_) => None,
    };
    let route = Route::Start {
        pending: start.pending.clone(),
        target,
    };
    if let Some(again) = again {
        if let Some(old) = again.ticket {
            s.orchestration.intake.outgoing.remove(&old);
            s.orchestration.gateway_start_tokens.remove(&old);
        }
        message.client_ref = again.message.client_ref;
        dispatch(s, computer, again.request, route, message);
        return true;
    }
    let (shepherd_pool_json, pool_json) = this_computers_pools(s);

    let mut body = serde_json::json!({
        "client_ref": message.client_ref,
        "goal": message.text,
        "cwd": trimmed_cwd,
        "attachments": message.attachments,
        "auto_approve": true,
    });
    // A gateway that routes messages picks the Lead and the review itself;
    // an older one needs both named, as before.
    if !gateway_routes(s, &computer) {
        let promoted_lead = start
            .asid
            .is_none()
            .then(|| resolve_shepherd_lead_for_new_start(s, &start.agent, start.model.as_ref()))
            .flatten();
        let lead_agent = promoted_lead
            .as_ref()
            .map(|p| p.agent.clone())
            .unwrap_or_else(|| start.agent.clone());
        let lead_model = match promoted_lead.as_ref() {
            Some(p) => p.model.clone(),
            None => start.model.clone(),
        };
        let asid = start.asid.as_deref();
        let reviewer = effective_reviewer_for(s, &lead_agent, asid);
        ensure_reviewer_catalog(s, &reviewer.agent);
        body["coordinator"] = serde_json::json!(lead_agent);
        body["model"] = serde_json::json!(lead_model.as_ref().map(format_gateway_model_id));
        body["variant"] = serde_json::json!(lead_model.and_then(|m| m.variant));
        body["reviewer"] = build_reviewer_spec_json(s, &reviewer);
        body["max_review_rounds"] = serde_json::json!(effective_max_rounds(s, asid));
        body["auto_failover"] = serde_json::json!(effective_auto_failover(s, asid));
        body["auto_review"] = serde_json::json!(effective_auto_review(s, asid));
    } else if start.asid.is_none() && start.explicit_lead {
        if !start.agent.trim().is_empty() {
            body["preferred_coordinator"] = serde_json::json!(start.agent);
        }
        if let Some(m) = start.model.as_ref() {
            body["model"] = serde_json::json!(format_gateway_model_id(m));
            if let Some(v) = m.variant.as_deref() {
                body["variant"] = serde_json::json!(v);
            }
        }
    }
    if !message.computer_ids.is_empty() {
        body["computer_ids"] = serde_json::json!(message.computer_ids);
    }
    // A gateway that keeps Shepherd settings uses its own pools: the hub
    // leaves these out for it. An older one gets this computer's.
    body["shepherd_pool"] = shepherd_pool_json;
    body["agent_pool"] = pool_json;
    if let Some(mode) = start.mode.as_deref() {
        body["mode"] = serde_json::json!(mode);
    }
    if let Some(asid) = start.asid.as_deref() {
        preserve_session_title(s, asid);
        body["asid"] = serde_json::json!(asid);
    }
    dispatch(
        s,
        computer,
        crate::hub::OrchestrationRequest::Start(body),
        route,
        message,
    );
    true
}

/// Send `message` as the ordinary prompt it was typed as.
fn send_plain(s: &mut UiState, target: Target, message: ShepherdMessage) {
    s.send(Command::Compose(ComposeCommand::Submit {
        token: message.token,
        target,
        deliver: Deliver::Prompt(message.text),
        attachments: message.attachments,
        computer_ids: message.computer_ids,
        delivery: message.delivery,
        auto_approve: false,
    }));
}

/// Take a run view (`{"run": …, …}`) a command answered with.
fn take_run_view(s: &mut UiState, computer: &str, view: &serde_json::Value) {
    let Some(run) = view.get("run").filter(|run| run.is_object()) else {
        return;
    };
    if merge_gateway_run(s, computer, run, Some(view)).is_some() {
        s.orchestration.runs.sort_by_key(|r| r.created_ms);
        s.sync_watch();
        persist_runs(s);
    }
}

/// Start `message` in `asid` instead of sending it as a requirement; when
/// no start is possible, the session gets it as typed.
fn start_instead(s: &mut UiState, asid: &str, message: ShepherdMessage) {
    let target = Target::Session(AgentSessionId(asid.to_string()));
    let fallback = message.clone();
    if !start_in_session(s, asid, message) {
        send_plain(s, target, fallback);
    }
}

/// A late answer to a message request that already shows as failed. Taken,
/// it clears the failure and is handled as any answer (`Some`); refused or
/// failed, the message stays failed and its Retry repeats the request.
fn late_answer(
    s: &mut UiState,
    ticket: u64,
    out: Outgoing,
    result: &Result<serde_json::Value, crate::hub::OrchestrationError>,
) -> Option<Outgoing> {
    let token = out.message.token;
    let intake = &mut s.orchestration.intake;
    let failed_here = matches!(
        intake.failed.get(&token),
        Some((_, Failed::Expired { ticket: t })) if *t == ticket
    );
    let home_here = intake
        .home_failed
        .as_ref()
        .is_some_and(|f| f.ticket == Some(ticket));
    let taken = matches!(result, Ok(answer) if answer.get("conflict").is_none());
    if !taken {
        s.orchestration.gateway_start_tokens.remove(&ticket);
        if home_here {
            if let Some(f) = intake.home_failed.as_mut() {
                f.ticket = None;
            }
        }
        if failed_here {
            if let Some(asid) = out.route.session().map(str::to_string) {
                intake
                    .failed
                    .insert(token, (asid, Failed::Sent(Box::new(out))));
            }
        }
        return None;
    }
    if failed_here {
        // Its echo waits on this answer again.
        intake.failed.remove(&token);
        s.echo_tokens.insert(token);
    }
    if home_here {
        // The text put back is the message taken: it leaves the Home
        // composer it went back to, so it is not started twice.
        intake.home_failed = None;
        let text = out.message.text.trim();
        match stored_computer(s, &out.computer) {
            Some(data) => {
                if data
                    .start_draft
                    .as_ref()
                    .is_some_and(|d| d.text.trim() == text)
                {
                    data.start_draft = Some(crate::ui::composer::fresh(""));
                }
            }
            None => {
                if s.start_draft.text.trim() == text {
                    s.start_draft = crate::ui::composer::fresh("");
                    s.persist_draft(crate::ui::Slot::Start);
                }
            }
        }
    }
    Some(out)
}

/// The answer to a message sent as a requirement of `run`.
fn on_requirement_answer(
    s: &mut UiState,
    out: Outgoing,
    result: Result<serde_json::Value, crate::hub::OrchestrationError>,
) {
    let Route::Requirement { asid, run } = out.route.clone() else {
        return;
    };
    let computer = out.computer.clone();
    match result {
        Ok(answer) => {
            if let Some(refused) = answer.get("conflict") {
                // The run finished meanwhile: the message starts work.
                if let Some(view) = refused.get("run") {
                    take_run_view(s, &computer, view);
                }
                start_instead(s, &asid, out.message);
                return;
            }
            take_run_view(s, &computer, &answer);
            s.echo_submitted(out.message.token, true);
            s.echo_rows(&asid);
            s.sync_watch();
        }
        // The gateway has no requirement route for this run: the message
        // starts work instead, once, and the next ones there do too.
        Err(err) if err.unsupported => {
            s.orchestration
                .intake
                .no_requirement
                .insert((computer, run));
            start_instead(s, &asid, out.message);
        }
        Err(err) => {
            let token = out.message.token;
            s.echo_submitted(token, false);
            keep_failed(s, token, &asid, Failed::Sent(Box::new(out)));
            notify_unsent(s, Some(err.message));
        }
    }
}

/// The answer to a switch request.
fn on_switch_answer(
    s: &mut UiState,
    request: IntakeTicket,
    result: Result<serde_json::Value, crate::hub::OrchestrationError>,
) {
    match request {
        IntakeTicket::SwitchRead { computer, asid } => {
            let answer = match result {
                Ok(answer) if answer.get("conflict").is_none() => answer,
                Err(err) if err.unsupported => {
                    s.orchestration.intake.switches.remove(&computer);
                    drop_unsent_switches(s, &computer);
                    return;
                }
                // Read again at its next connect; the switch stays local.
                _ => return,
            };
            s.orchestration.intake.switches.insert(computer.clone());
            let local = s.cfg.ui.mao.session_overrides.get(&asid).copied();
            // A change made here that the gateway has not taken stands.
            if is_unsent(s, &computer, &asid) {
                let writing = s.orchestration.intake.tickets.values().any(|t| {
                    matches!(t, IntakeTicket::SwitchWrite { computer: c, asid: a, .. }
                        if *c == computer && *a == asid)
                });
                match (local, writing) {
                    (Some(on), false) => send_switch_write(s, computer, &asid, on, false),
                    // The local value is gone: nothing is left to send.
                    (None, _) => mark_unsent(s, &computer, &asid, false),
                    _ => {}
                }
                return;
            }
            match answer.get("enabled").and_then(|v| v.as_bool()) {
                Some(on) => store_session_switch(s, &asid, on),
                // A gateway that has no switch for this session takes the
                // local one, once.
                None => {
                    if let Some(on) = local {
                        mark_unsent(s, &computer, &asid, true);
                        send_switch_write(s, computer, &asid, on, false);
                    }
                }
            }
        }
        IntakeTicket::SwitchWrite {
            computer,
            asid,
            enabled,
            announce,
        } => match result {
            Ok(answer) if answer.get("conflict").is_none() => {
                s.orchestration.intake.switches.insert(computer.clone());
                if s.cfg.ui.mao.session_overrides.get(&asid) == Some(&enabled) {
                    mark_unsent(s, &computer, &asid, false);
                }
            }
            Ok(_) => {}
            Err(err) if err.unsupported => {
                s.orchestration.intake.switches.remove(&computer);
                drop_unsent_switches(s, &computer);
            }
            // The change stays unsent and goes again at the next read.
            Err(err) => {
                if announce {
                    s.notify(
                        ToastLevel::Error,
                        tr(s.cfg.general.language, "Could not save"),
                        Some(err.message),
                    );
                }
            }
        },
    }
}

/// Whether the switch of `asid` was changed here and `computer`'s gateway
/// has not taken the change yet.
fn is_unsent(s: &UiState, computer: &str, asid: &str) -> bool {
    s.cfg
        .ui
        .mao
        .session_switches_unsent
        .get(computer)
        .is_some_and(|asids| asids.contains(asid))
}

/// Record (or clear) a switch change `computer`'s gateway has not taken;
/// kept with the local switches, so it survives a restart.
fn mark_unsent(s: &mut UiState, computer: &str, asid: &str, unsent: bool) {
    if is_unsent(s, computer, asid) == unsent {
        return;
    }
    let mut next = s.cfg.ui.mao.clone();
    let unsent_here = next
        .session_switches_unsent
        .entry(computer.to_string())
        .or_default();
    if unsent {
        if unsent_here.len() >= 256 {
            let oldest = unsent_here.iter().next().cloned();
            if let Some(oldest) = oldest {
                unsent_here.remove(&oldest);
            }
        }
        unsent_here.insert(asid.to_string());
    } else {
        unsent_here.remove(asid);
        if unsent_here.is_empty() {
            next.session_switches_unsent.remove(computer);
        }
    }
    store_mao_prefs(s, next);
}

/// `computer`'s gateway keeps no switches: changes made here are only
/// local, and nothing waits to be sent there.
fn drop_unsent_switches(s: &mut UiState, computer: &str) {
    if s.cfg.ui.mao.session_switches_unsent.contains_key(computer) {
        let mut next = s.cfg.ui.mao.clone();
        next.session_switches_unsent.remove(computer);
        store_mao_prefs(s, next);
    }
}

/// Ask `computer`'s gateway for the switch of `asid`; the answer is taken
/// when it arrives.
fn send_switch_read(s: &mut UiState, computer: String, asid: &str) {
    if !s
        .orchestration
        .intake
        .switch_reads
        .insert((computer.clone(), asid.to_string()))
    {
        return;
    }
    let ticket = next_ticket(s);
    s.orchestration.intake.tickets.insert(
        ticket,
        IntakeTicket::SwitchRead {
            computer: computer.clone(),
            asid: asid.to_string(),
        },
    );
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: crate::hub::OrchestrationRequest::Call {
            method: crate::hub::CallMethod::Get,
            path: format!("sessions/{asid}"),
            body: None,
        },
    });
}

fn send_switch_write(s: &mut UiState, computer: String, asid: &str, enabled: bool, announce: bool) {
    let ticket = next_ticket(s);
    s.orchestration.intake.tickets.insert(
        ticket,
        IntakeTicket::SwitchWrite {
            computer: computer.clone(),
            asid: asid.to_string(),
            enabled,
            announce,
        },
    );
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: crate::hub::OrchestrationRequest::Call {
            method: crate::hub::CallMethod::Put,
            path: format!("sessions/{asid}"),
            body: Some(serde_json::json!({"enabled": enabled})),
        },
    });
}

/// The switch of `asid` was changed here (the local value is kept): it
/// waits to be taken by the gateway of its computer, which is told now when
/// it keeps switches, or at its report when it has not reported yet.
pub(super) fn write_session_switch(s: &mut UiState, asid: &str, enabled: bool) {
    let Some(computer) = session_computer(s, asid) else {
        return;
    };
    if reported(s, &computer) && !may_keep_switches(s, &computer) {
        return;
    }
    mark_unsent(s, &computer, asid, true);
    if may_keep_switches(s, &computer) {
        send_switch_write(s, computer, asid, enabled, true);
    }
}

/// Read the switches this Desktop holds for sessions on `computer`. At a
/// connect (`restart`) every session is read again; otherwise only those
/// not read since.
fn read_session_switches(s: &mut UiState, computer: &str, restart: bool) {
    let key = crate::config::normalize_active_computer(computer);
    if restart {
        let intake = &mut s.orchestration.intake;
        intake.switch_reads.retain(|(c, _)| *c != key);
        intake.selected_read = None;
        // Reads sent to it before are answered by now or never.
        intake.tickets.retain(
            |_, t| !matches!(t, IntakeTicket::SwitchRead { computer, .. } if *computer == key),
        );
    }
    if !plugin_enabled(s) || !gateway_dispatch_available(s) || !may_keep_switches(s, &key) {
        return;
    }
    let unsent: Vec<String> = s
        .cfg
        .ui
        .mao
        .session_switches_unsent
        .get(&key)
        .map(|asids| asids.iter().cloned().collect())
        .unwrap_or_default();
    // An edit whose local value is gone, or whose session is known to live
    // on another computer, has nothing left to send there.
    let (unsent, stale): (Vec<String>, Vec<String>) = unsent.into_iter().partition(|asid| {
        s.cfg.ui.mao.session_overrides.contains_key(asid)
            && session_computer(s, asid).is_none_or(|c| c == key)
    });
    for asid in stale {
        mark_unsent(s, &key, &asid, false);
    }
    let mut asids: Vec<String> = s
        .selected
        .iter()
        .chain(s.cfg.ui.mao.session_overrides.keys())
        .filter(|asid| !asid.starts_with("new-"))
        .filter(|asid| session_computer(s, asid).as_deref() == Some(key.as_str()))
        .cloned()
        .collect();
    asids.extend(unsent);
    let mut seen = HashSet::new();
    asids.retain(|asid| seen.insert(asid.clone()));
    for asid in asids.into_iter().take(32) {
        send_switch_read(s, key.clone(), &asid);
    }
}

/// Read the switch of the session shown, once per connect of its computer
/// (nothing waits on the answer).
fn read_selected_session_switch(s: &mut UiState) {
    if s.orchestration.intake.selected_read == s.selected {
        return;
    }
    if !plugin_enabled(s) || !gateway_dispatch_available(s) {
        return;
    }
    let Some(asid) = s.selected.clone().filter(|a| !a.starts_with("new-")) else {
        return;
    };
    let Some(computer) = session_computer(s, &asid) else {
        return;
    };
    s.orchestration.intake.selected_read = Some(asid.clone());
    if may_keep_switches(s, &computer) {
        send_switch_read(s, computer, &asid);
    }
}

/// An `orchestration.settings` frame about one session's switch, from
/// this or another device, sent by `computer`'s gateway.
fn on_session_switch_frame(s: &mut UiState, computer: &str, frame: &serde_json::Value) {
    let key = crate::config::normalize_active_computer(computer);
    let Some(asid) = frame.get("asid").and_then(|v| v.as_str()) else {
        return;
    };
    // The same id on another computer is another session.
    if session_computer(s, asid).is_some_and(|c| c != key) {
        return;
    }
    s.orchestration.intake.switches.insert(key.clone());
    if let Some(on) = frame.get("enabled").and_then(|v| v.as_bool()) {
        // The gateway's latest value, newer than any change of ours it has
        // not taken.
        mark_unsent(s, &key, asid, false);
        store_session_switch(s, asid, on);
    }
}

pub fn request_gateway_read(s: &mut UiState, run_id: &str) {
    let computer = s.current_computer().to_string();
    if computer.is_empty() || computer == "all" {
        return;
    }
    send_gateway_read(s, computer, run_id);
}

fn send_gateway_read(s: &mut UiState, computer: String, run_id: &str) {
    let ticket = s.next_token;
    s.next_token += 1;
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: crate::hub::OrchestrationRequest::Read(run_id.to_string()),
    });
}

/// Automatically refresh active Gateway-managed orchestrations (including
/// cross-machine Reviewers whose sessions do not emit local Idle events).
pub fn poll_active_gateway_runs(s: &mut UiState, force: bool) {
    read_selected_session_switch(s);
    if !gateway_dispatch_available(s) || runs_arrive_live(s) {
        return;
    }
    // Reads go to the shown computer, which knows only its own runs.
    let computer = crate::config::normalize_active_computer(s.current_computer());
    let active_ids: Vec<String> = s
        .orchestration
        .runs
        .iter()
        .rev()
        .filter(|r| {
            r.id.starts_with("o_")
                && r.is_active()
                && crate::config::normalize_active_computer(&r.computer) == computer
        })
        .take(4)
        .map(|r| r.id.clone())
        .collect();
    if active_ids.is_empty() {
        return;
    }
    let now = now_ms();
    let interval_ms = if force { 1_000 } else { 3_000 };
    if now.saturating_sub(s.orchestration.last_gateway_poll_ms) < interval_ms {
        return;
    }
    s.orchestration.last_gateway_poll_ms = now;
    for id in active_ids {
        request_gateway_read(s, &id);
    }
}

/// Whether the current computer's gateway sends run changes by itself, so
/// nothing needs to ask for them.
pub(super) fn runs_arrive_live(s: &UiState) -> bool {
    s.orchestration
        .live_computers
        .contains(&crate::config::normalize_active_computer(
            s.current_computer(),
        ))
}

/// Record whether `computer`'s runs arrive live.
pub fn note_gateway_feed(s: &mut UiState, computer: &str, live: bool) {
    let computer = crate::config::normalize_active_computer(computer);
    if live {
        s.orchestration.live_computers.insert(computer);
    } else {
        s.orchestration.live_computers.remove(&computer);
    }
}

/// `computer`'s run feed (re)started or missed changes: record whether runs
/// arrive live, and read the list again when it is the current computer and
/// the Shepherd settings when they live on its gateway. Only the shown
/// computer has a run feed.
pub fn on_gateway_feed(s: &mut UiState, computer: &str, live: bool) {
    note_gateway_feed(s, computer, live);
    request_settings_read(s, computer);
    super::bots::on_feed(s, computer);
    if crate::config::normalize_active_computer(computer)
        == crate::config::normalize_active_computer(s.current_computer())
    {
        request_gateway_sync(s);
    }
}

pub fn ensure_gateway_synced(s: &mut UiState) {
    let computer = s.current_computer().to_string();
    if computer.is_empty() || computer == "all" {
        return;
    }
    if s.orchestration.synced_computers.insert(computer) {
        request_gateway_sync(s);
    }
}

pub fn request_gateway_sync(s: &mut UiState) {
    let computer = s.current_computer().to_string();
    if computer.is_empty() || computer == "all" {
        return;
    }
    let ticket = s.next_token;
    s.next_token += 1;
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: crate::hub::OrchestrationRequest::List,
    });
}

/// The session a start's answer names, until the list brings it.
fn session_stub(
    real_asid: &str,
    agent_id: &str,
    dir: Option<String>,
    goal: Option<&str>,
) -> Option<muqun_gateway::agents::AgentSessionInfo> {
    let title = goal
        .map(|g| concise_excerpt(g, 40))
        .unwrap_or_else(|| agent_id.to_string());
    serde_json::from_value(serde_json::json!({
        "asid": real_asid,
        "agent_id": agent_id,
        "title": title,
        "directory": dir,
        "status": "busy",
        "updated_ms": now_ms(),
    }))
    .ok()
}

/// Take the session a start on `computer` answered with. It is filed under
/// that computer whenever the answer comes, and opened only when that
/// computer is the one shown.
#[allow(clippy::too_many_arguments)]
fn adopt_gateway_coder_session(
    s: &mut UiState,
    computer: &str,
    pending_asid: &str,
    token: u64,
    real_asid: &str,
    agent_id: &str,
    dir: Option<String>,
    goal: Option<&str>,
) {
    if stored_computer(s, computer).is_some() {
        adopt_elsewhere(
            s,
            computer,
            pending_asid,
            token,
            real_asid,
            agent_id,
            dir,
            goal,
        );
        return;
    }
    let switched_to_new_session = pending_asid.starts_with("new-") || real_asid != pending_asid;
    if switched_to_new_session {
        if s.session_by_id(real_asid).is_none() {
            if let Some(stub) = session_stub(real_asid, agent_id, dir, goal) {
                s.sessions.insert(0, stub);
            }
        }
        if pending_asid.starts_with("new-")
            && s.pending_start.as_ref().is_some_and(|(_, t)| *t == token)
        {
            s.adopt_created_session(real_asid);
            // The start answers after its prompt went out, so the first rows
            // streamed before this session was watched: read them once, and
            // hold the rows that stream in meanwhile.
            s.timelines.entry(real_asid.to_string()).or_default();
            s.adoption_reads
                .insert(real_asid.to_string(), super::AdoptionRead::Read);
            s.send(Command::OpenSession(AgentSessionId(real_asid.to_string())));
        } else if real_asid != pending_asid {
            s.open_session(real_asid);
        }
        s.echo_submitted(token, true);
        s.echo_rows(real_asid);
        if pending_asid.starts_with("new-") {
            s.orchestration.enabled_sessions.remove(pending_asid);
        }
        if s.cfg.ui.mao.session_overrides.get(real_asid) != Some(&false) {
            s.orchestration
                .enabled_sessions
                .insert(real_asid.to_string());
            set_session_mao_override(s, real_asid, true);
        }
        s.auto_approve.insert(real_asid.to_string(), true);
        s.send(Command::FocusSession(AgentSessionId(real_asid.to_string())));
        if let Some(info) = s.session_by_id(real_asid).cloned() {
            s.session_opened(&info);
        }
    } else {
        s.echo_submitted(token, true);
        s.echo_rows(real_asid);
        if s.cfg.ui.mao.session_overrides.get(real_asid) != Some(&false) {
            s.orchestration
                .enabled_sessions
                .insert(real_asid.to_string());
        }
        s.auto_approve.insert(real_asid.to_string(), true);
    }
    s.status = "Running…".into();
    s.sync_watch();
}

/// The gateway took start `token` of `computer`, which is not shown: its
/// echo there shows as sent, and its composer may send again.
fn mark_sent_elsewhere(s: &mut UiState, computer: &str, pending_asid: &str, token: u64) {
    s.echo_submitted(token, true);
    if let Some(echo) = stored_computer(s, computer)
        .and_then(|data| data.echoes.get_mut(pending_asid))
        .and_then(|echoes| echoes.iter_mut().find(|e| e.token == token))
    {
        echo.state = crate::ui::echo::EchoState::Sent;
        echo.at = std::time::Instant::now();
    }
}

/// [`adopt_gateway_coder_session`] for a computer that is not shown: the
/// session joins that computer's list in place of its placeholder, and
/// nothing is opened or focused.
#[allow(clippy::too_many_arguments)]
fn adopt_elsewhere(
    s: &mut UiState,
    computer: &str,
    pending_asid: &str,
    token: u64,
    real_asid: &str,
    agent_id: &str,
    dir: Option<String>,
    goal: Option<&str>,
) {
    let new = pending_asid.starts_with("new-") || real_asid != pending_asid;
    mark_sent_elsewhere(s, computer, pending_asid, token);
    if let Some(data) = stored_computer(s, computer) {
        // A Home start's placeholder gives way to the session, with its
        // message; a session the start was typed in stays.
        if pending_asid.starts_with("new-") {
            if let Some(echoes) = drop_placeholder(data, pending_asid) {
                data.echoes
                    .entry(real_asid.to_string())
                    .or_default()
                    .extend(echoes);
            }
        }
        if new && !data.sessions.iter().any(|i| i.asid.0 == real_asid) {
            if let Some(stub) = session_stub(real_asid, agent_id, dir, goal) {
                data.sessions.insert(0, stub);
            }
        }
    }
    if pending_asid.starts_with("new-") {
        s.orchestration.enabled_sessions.remove(pending_asid);
    }
    if s.cfg.ui.mao.session_overrides.get(real_asid) != Some(&false) {
        s.orchestration
            .enabled_sessions
            .insert(real_asid.to_string());
        if new {
            set_session_mao_override(s, real_asid, true);
        }
    }
    s.auto_approve.insert(real_asid.to_string(), true);
}

pub fn on_gateway_orchestration(
    s: &mut UiState,
    computer: &str,
    ticket: u64,
    result: Result<serde_json::Value, crate::hub::OrchestrationError>,
) {
    if super::run_settings::on_answer(s, ticket, &result) {
        return;
    }
    if super::bots::on_answer(s, ticket, &result) {
        return;
    }
    // A settings answer belongs to the gateway its request went to.
    if let Some((target, settings)) = s.orchestration.settings_tickets.remove(&ticket) {
        on_settings_answer(s, &target, ticket, settings, result);
        return;
    }
    // A run button's answer.
    if let Some(press) = s.orchestration.control_tickets.remove(&ticket) {
        actions::on_control_answer(s, computer, press, result);
        return;
    }
    if let Some(request) = s.orchestration.intake.tickets.remove(&ticket) {
        on_switch_answer(s, request, result);
        return;
    }
    let out = match s.orchestration.intake.outgoing.remove(&ticket) {
        Some(out) if out.expired => match late_answer(s, ticket, out, &result) {
            Some(out) => Some(out),
            None => return,
        },
        other => other,
    };
    let out = match out {
        Some(out) if matches!(out.route, Route::Requirement { .. }) => {
            on_requirement_answer(s, out, result);
            return;
        }
        other => other,
    };
    let pending_start = s.orchestration.gateway_start_tokens.remove(&ticket);
    // A start the gateway refused (409) failed, outright.
    let conflict_code = pending_start
        .as_ref()
        .and(result.as_ref().ok())
        .and_then(|a| {
            a.pointer("/conflict/error/code")
                .or_else(|| a.pointer("/conflict/code"))
                .and_then(|v| v.as_str())
        })
        .map(str::to_owned);
    let refused =
        pending_start.is_some() && matches!(&result, Ok(a) if a.get("conflict").is_some());
    let result = match result {
        Ok(answer) if refused => Err(crate::hub::OrchestrationError {
            message: answer
                .pointer("/conflict/error/message")
                .or_else(|| answer.pointer("/conflict/message"))
                .or_else(|| answer.pointer("/conflict/error/code"))
                .or_else(|| answer.pointer("/conflict/code"))
                .and_then(|v| v.as_str())
                .unwrap_or("conflict")
                .to_string(),
            uncertain: false,
            unsupported: false,
        }),
        other => other,
    };
    let payload = match result {
        Ok(payload) => payload,
        Err(err) => {
            // A gateway that does not start runs: the message goes as typed,
            // and so do the next ones there until it reports again.
            if err.unsupported && pending_start.is_some() {
                let key = crate::config::normalize_active_computer(computer);
                let intake = &mut s.orchestration.intake;
                intake.routing.remove(&key);
                intake.no_orchestration.insert(key);
                if let Some(Outgoing {
                    route: Route::Start { target, .. },
                    message,
                    ..
                }) = out
                {
                    send_plain(s, target, message);
                }
                return;
            }
            let Some((pending_asid, token)) = pending_start else {
                return;
            };
            // When the person sends a prompt or attachment inside an already-open
            // session and the Gateway definitively refuses before dispatching an
            // orchestration (`lead_unavailable`, `coordinator_unavailable`, or
            // `shepherd_off` — never `run_active`, `client_ref_conflict`, or an
            // uncertain network failure), deliver the prompt and its attachments
            // straight to that session instead of blocking chat.
            let plain_session_fallback = matches!(
                conflict_code.as_deref(),
                Some("lead_unavailable" | "coordinator_unavailable" | "shepherd_off")
            ) || (!err.uncertain
                && conflict_code.is_none()
                && (err.message.contains("cannot lead an orchestration now")
                    || err.message.contains("Orchestration is switched off")
                    || err.message.contains("cannot carry attachments")));
            match out {
                Some(Outgoing {
                    route:
                        Route::Start {
                            target: Target::Session(asid),
                            ..
                        },
                    message,
                    ..
                }) if plain_session_fallback => {
                    if conflict_code.as_deref() == Some("shepherd_off")
                        || err.message.contains("Orchestration is switched off")
                    {
                        store_session_switch(s, &asid.0, false);
                    }
                    send_plain(s, Target::Session(asid), message);
                }
                // A message typed in a session shows as failed. Its Retry
                // repeats the request, which may have been taken; after a
                // refusal it is routed anew.
                Some(out) if out.route.session().is_some() => {
                    let asid = pending_asid;
                    s.echo_submitted(token, false);
                    let failed = if refused {
                        Failed::Unsent {
                            message: out.message,
                        }
                    } else {
                        Failed::Sent(Box::new(out))
                    };
                    keep_failed(s, token, &asid, failed);
                    s.notify(
                        ToastLevel::Error,
                        tr(s.cfg.general.language, "Failed to start orchestration"),
                        Some(err.message),
                    );
                }
                // A start from Home: its text goes back into the Home
                // composer.
                out => {
                    // Refused outright, it is sent anew when started again.
                    let stash = out
                        .as_ref()
                        .filter(|_| !refused)
                        .and_then(|o| HomeFailed::of(o, None));
                    fail_home_start(s, &pending_asid, token, stash, Some(err.message));
                }
            }
            return;
        }
    };
    let computer = if computer.is_empty() || computer == "self" {
        "local"
    } else {
        computer
    };
    // A start's answer belongs to the computer it was sent to.
    let start_computer = out
        .as_ref()
        .map_or_else(|| computer.to_string(), |o| o.computer.clone());
    if let Some((pending_asid, token)) = pending_start.as_ref() {
        // How a gateway that routes messages took this one.
        match payload.get("routed").and_then(|v| v.as_str()) {
            Some("plain") => {
                if let Some(Outgoing {
                    route: Route::Start { target, .. },
                    message,
                    ..
                }) = out
                {
                    send_plain(s, target, message);
                }
                return;
            }
            Some("requirement") => {
                take_run_view(s, computer, &payload);
                s.echo_submitted(*token, true);
                s.echo_rows(pending_asid);
                s.sync_watch();
                return;
            }
            _ => {}
        }
    }
    let mut changed = false;
    let mut newly_reviewing: Vec<(String, String)> = Vec::new();
    if let Some(runs) = payload.get("runs").and_then(|v| v.as_array()) {
        let mut advanced = Vec::new();
        for raw in runs {
            let id = raw.get("id").and_then(|v| v.as_str()).unwrap_or_default();
            let held = s
                .orchestration
                .runs
                .iter()
                .find(|r| r.id == id)
                .map(|r| r.rev);
            if let Some(pair) = merge_gateway_run(s, computer, raw, None) {
                changed = true;
                if let Some(rev_pair) = pair {
                    newly_reviewing.push(rev_pair);
                }
                let rev = s
                    .orchestration
                    .runs
                    .iter()
                    .find(|r| r.id == id)
                    .map(|r| r.rev);
                if held.is_none_or(|held| rev > Some(held)) {
                    advanced.push(id.to_string());
                }
            }
        }
        // List rows carry no sub-tasks: read each run that is new here or
        // moved on, once. Without a live feed, polling reads them.
        if s.orchestration
            .live_computers
            .contains(&crate::config::normalize_active_computer(computer))
        {
            for id in advanced {
                send_gateway_read(s, computer.to_string(), &id);
            }
        }
    } else if let Some(single) = payload.get("run") {
        if let Some(pair) = merge_gateway_run(s, computer, single, Some(&payload)) {
            changed = true;
            if let Some(rev_pair) = pair {
                newly_reviewing.push(rev_pair);
            }
        }
    }

    if let Some((pending_asid, token)) = pending_start {
        let run_id = payload
            .pointer("/run/id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let coder_asid = payload
            .pointer("/coder/asid")
            .or_else(|| payload.pointer("/run/state/coder_asid"))
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let shown = stored_computer(s, &start_computer).is_none();
        if let (Some(id), true) = (&run_id, shown) {
            s.orchestration.selected_run = Some(id.clone());
        }
        if let Some(real_asid) = coder_asid {
            let agent_id = payload
                .pointer("/coder/agent")
                .or_else(|| payload.pointer("/run/request/coordinator"))
                .and_then(|v| v.as_str())
                .unwrap_or(&s.start_agent)
                .to_string();
            let dir = payload
                .pointer("/run/request/cwd")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let goal = payload
                .pointer("/run/request/goal")
                .and_then(|v| v.as_str());
            adopt_gateway_coder_session(
                s,
                &start_computer,
                &pending_asid,
                token,
                &real_asid,
                &agent_id,
                dir,
                goal,
            );
        } else {
            // Gateway accepted the orchestration request, even if the coder session
            // binding is not yet in this response (e.g. LocalHub or async binding).
            // It is marked on its own computer, shown or not, and its run is
            // read there.
            if shown {
                s.echo_submitted(token, true);
                s.echo_rows(&pending_asid);
                s.status = "Running…".into();
            } else {
                mark_sent_elsewhere(s, &start_computer, &pending_asid, token);
            }
            if let Some(id) = run_id {
                s.orchestration
                    .pending_start_runs
                    .insert(id.clone(), (pending_asid, token));
                let live = s
                    .orchestration
                    .live_computers
                    .contains(&crate::config::normalize_active_computer(&start_computer));
                if !live {
                    send_gateway_read(s, start_computer.clone(), &id);
                }
            }
            s.sync_watch();
        }
    }

    // Complete deferred session adoption for accepted starts once a subsequent Read/List
    // delivers the canonical coder_asid.
    struct DeferredCoderAdoption {
        run_id: String,
        computer: String,
        pending_asid: String,
        token: u64,
        real_asid: String,
        agent_id: String,
        dir: Option<String>,
        goal: String,
    }
    let resolved_pending: Vec<DeferredCoderAdoption> = s
        .orchestration
        .pending_start_runs
        .iter()
        .filter_map(|(run_id, (pending_asid, token))| {
            let run = s.orchestration.runs.iter().find(|r| &r.id == run_id)?;
            if run.coder_asid.is_empty() || run.coder_asid.starts_with("new-") {
                return None;
            }
            Some(DeferredCoderAdoption {
                run_id: run_id.clone(),
                computer: run.computer.clone(),
                pending_asid: pending_asid.clone(),
                token: *token,
                real_asid: run.coder_asid.clone(),
                agent_id: run.coder.agent.clone(),
                dir: (!run.cwd.is_empty()).then(|| run.cwd.clone()),
                goal: run.goal.clone(),
            })
        })
        .collect();
    for item in resolved_pending {
        s.orchestration.pending_start_runs.remove(&item.run_id);
        adopt_gateway_coder_session(
            s,
            &item.computer,
            &item.pending_asid,
            item.token,
            &item.real_asid,
            &item.agent_id,
            item.dir,
            Some(&item.goal),
        );
    }

    for (coder_asid, rev_asid) in newly_reviewing {
        s.remember_subagent_context(&rev_asid, Some(&coder_asid));
        s.timelines.entry(rev_asid.clone()).or_default();
        if s.mode == Mode::Session
            && s.selected.as_deref() == Some(coder_asid.as_str())
            && coder_asid != rev_asid
        {
            s.open_detail(&coder_asid, &rev_asid);
        }
    }

    if changed {
        s.orchestration.runs.sort_by_key(|r| r.created_ms);
        // Another computer's answer selects nothing on this one.
        let shown = crate::config::normalize_active_computer(computer)
            == crate::config::normalize_active_computer(s.current_computer());
        if shown && s.orchestration.selected_run.is_none() {
            s.orchestration.selected_run = s.orchestration.runs.last().map(|r| r.id.clone());
        }
        s.sync_watch();
        persist_runs(s);
    }
}

pub(in crate::ui) fn parse_gateway_model(
    model: Option<&str>,
    variant: Option<&str>,
) -> Option<ModelRef> {
    let model = model.map(str::trim).filter(|m| !m.is_empty())?;
    let (provider_id, model_id) = match model.split_once('/') {
        Some((p, m)) => (p.to_string(), m.to_string()),
        None => (String::new(), model.to_string()),
    };
    Some(ModelRef {
        provider_id,
        model_id,
        variant: variant
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
    })
}

fn parse_candidate_status_list(val: Option<&serde_json::Value>) -> Vec<MaoCandidateStatus> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let spec = c.get("spec")?;
                    Some(MaoCandidateStatus {
                        agent: spec.get("agent")?.as_str()?.to_string(),
                        model: spec
                            .get("model")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        health: c
                            .get("health")
                            .and_then(|v| v.as_str())
                            .unwrap_or("healthy")
                            .to_string(),
                        reason: c.get("reason").and_then(|v| v.as_str()).map(str::to_string),
                        remaining_pct: c
                            .get("remaining_pct")
                            .and_then(|v| v.as_u64())
                            .map(|n| n.min(100) as u8),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_route_decision(val: &serde_json::Value) -> Option<MaoRouteDecision> {
    if val.is_null() {
        return None;
    }
    let candidates = parse_candidate_status_list(val.get("candidates"));
    Some(MaoRouteDecision {
        engine: val
            .get("engine")
            .and_then(|v| v.as_str())
            .unwrap_or("signal_cascade")
            .to_string(),
        action: val
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("stay")
            .to_string(),
        cache_warm: val
            .get("cache_warm")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        skip_review: val
            .get("skip_review")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        chosen_agent: val
            .get("chosen_agent")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        chosen_model: val
            .get("chosen_model")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        reason: val
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        latency_ms: val.get("latency_ms").and_then(|v| v.as_u64()).unwrap_or(0),
        candidates,
    })
}

fn remember_run_child_contexts(s: &mut UiState, run: &MaoRun) {
    let parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
        .then_some(run.coder_asid.as_str());
    if let Some(ref rev) = run.reviewer_asid {
        if !rev.is_empty() && !rev.starts_with("new-") && parent != Some(rev.as_str()) {
            let agent = (!run.reviewer.agent.is_empty()).then_some(run.reviewer.agent.as_str());
            s.remember_subagent_context_with_agent(rev, parent, agent);
        }
    }
    if let Some(ref adv) = run.advisor_asid {
        if !adv.is_empty() && !adv.starts_with("new-") && parent != Some(adv.as_str()) {
            s.remember_subagent_context_with_agent(adv, parent, run.advisor_agent.as_deref());
        }
    }
    for sub in &run.subtasks {
        if let Some(ref sub_asid) = sub.asid {
            if !sub_asid.is_empty()
                && !sub_asid.starts_with("new-")
                && parent != Some(sub_asid.as_str())
            {
                s.remember_subagent_context_with_agent(sub_asid, parent, sub.agent_id.as_deref());
            }
        }
    }
    for step in &run.steps {
        if matches!(step.kind, MaoStepKind::Review | MaoStepKind::Advisor) {
            if let Some(ref step_asid) = step.asid {
                if !step_asid.is_empty()
                    && !step_asid.starts_with("new-")
                    && parent != Some(step_asid.as_str())
                {
                    s.remember_subagent_context(step_asid, parent);
                }
            }
        }
    }
}

/// Merge one gateway run (`raw`, a `run` object or a `GET /api/orchestrations`
/// row, which carries its own `rev` and `attention`) into the list. `view` is
/// the whole `GET /api/orchestrations/{id}` object around it, when there is
/// one: its subtasks, revision and attention line. A view older than the run held
/// (lower `rev`) is ignored; `rev` 0 comes from a gateway that keeps none.
pub(super) fn merge_gateway_run(
    s: &mut UiState,
    computer: &str,
    raw: &serde_json::Value,
    view: Option<&serde_json::Value>,
) -> Option<Option<(String, String)>> {
    let id = raw.get("id").and_then(|v| v.as_str())?;
    let revision = view
        .and_then(|v| v.get("rev"))
        .or_else(|| raw.get("rev"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if revision != 0
        && s.orchestration
            .runs
            .iter()
            .any(|r| r.id == id && revision < r.rev)
    {
        return None;
    }
    let attention = view
        .and_then(|v| v.get("attention"))
        .or_else(|| raw.get("attention"))
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value::<MaoAttention>(v.clone()).ok());
    let top_subtasks = view
        .and_then(|v| v.get("subtasks"))
        .and_then(|v| v.as_array());
    let req = raw.get("request")?;
    let rev = req.get("reviewer").filter(|v| !v.is_null());
    let has_route = raw
        .pointer("/state/route_decision")
        .is_some_and(|v| !v.is_null());
    if rev.is_none() && !has_route {
        return None;
    }
    let goal = req
        .get("goal")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let cwd = req
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let st = raw.get("state");
    let active_coder = st
        .and_then(|v| v.get("active_coder"))
        .filter(|v| !v.is_null());
    let active_reviewer = st
        .and_then(|v| v.get("active_reviewer"))
        .filter(|v| !v.is_null());
    let coder = if let Some(ac) = active_coder {
        // Read every field from `active_coder` exclusively so an agent-default
        // failover entry never inherits the original coder's model/variant/machine.
        MaoRole {
            agent: ac
                .get("agent")
                .and_then(|v| v.as_str())
                .unwrap_or("codex")
                .to_string(),
            model: parse_gateway_model(
                ac.get("model").and_then(|v| v.as_str()),
                ac.get("variant").and_then(|v| v.as_str()),
            ),
            machine: ac
                .get("machine")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        }
    } else {
        MaoRole {
            agent: req
                .get("coordinator")
                .and_then(|v| v.as_str())
                .unwrap_or("codex")
                .to_string(),
            model: parse_gateway_model(
                req.get("model").and_then(|v| v.as_str()),
                req.get("variant").and_then(|v| v.as_str()),
            ),
            machine: req
                .get("machine")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        }
    };
    let eff_rev = active_reviewer.or(rev);
    let reviewer = MaoRole {
        agent: eff_rev
            .and_then(|r| r.get("agent"))
            .and_then(|v| v.as_str())
            .unwrap_or(&coder.agent)
            .to_string(),
        model: parse_gateway_model(
            eff_rev
                .and_then(|r| r.get("model"))
                .and_then(|v| v.as_str()),
            eff_rev
                .and_then(|r| r.get("variant"))
                .and_then(|v| v.as_str()),
        ),
        machine: eff_rev
            .and_then(|r| r.get("machine"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
    };
    let created_ms = raw.get("created_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    let round = st
        .and_then(|v| v.get("round"))
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .clamp(1, 5) as u8;
    let max_rounds = st
        .and_then(|v| v.get("max_rounds"))
        .and_then(|v| v.as_u64())
        .or_else(|| req.get("max_review_rounds").and_then(|v| v.as_u64()))
        .unwrap_or(2)
        .clamp(1, 5) as u8;
    let coder_asid = st
        .and_then(|v| v.get("coder_asid"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let reviewer_asid = st
        .and_then(|v| v.get("reviewer_asid"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let base_commit = st
        .and_then(|v| v.get("base_commit"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let base_commits: std::collections::BTreeMap<String, String> = st
        .and_then(|v| v.get("base_commits"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let coder_summary = st
        .and_then(|v| v.get("coder_summary"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let review_summary = st
        .and_then(|v| v.get("review_summary"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let mao_phase = st
        .and_then(|v| v.get("mao_phase"))
        .and_then(|v| v.as_str())
        .unwrap_or("coding");
    let phase = match mao_phase {
        "approved" => MaoPhase::Approved {
            round,
            summary: review_summary.clone(),
        },
        "reviewing" => MaoPhase::Reviewing { round },
        "changes_requested" => MaoPhase::ChangesRequested {
            round,
            feedback: review_summary.clone(),
        },
        "failed" => MaoPhase::Failed {
            error: if review_summary.is_empty() {
                "Failed".into()
            } else {
                review_summary.clone()
            },
        },
        "cancelled" => MaoPhase::Cancelled,
        _ => MaoPhase::Coding { round },
    };
    let route_decision = st
        .and_then(|v| v.get("route_decision"))
        .and_then(parse_route_decision);
    let worker_statuses = parse_candidate_status_list(st.and_then(|v| v.get("worker_statuses")));
    let model_led = req
        .get("auto_review")
        .and_then(|v| v.as_bool())
        .is_some_and(|ar| !ar)
        || st
            .and_then(|v| v.get("verdict"))
            .and_then(|v| v.as_str())
            .is_some_and(|vd| vd == "model_led");
    let skip_review = st
        .and_then(|v| v.get("skip_review"))
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| route_decision.as_ref().is_some_and(|d| d.skip_review));
    let advisor_agent = st
        .and_then(|v| v.get("advisor_agent"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let advisor_asid = st
        .and_then(|v| v.get("advisor_asid"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let advisor_running = st
        .and_then(|v| v.get("advisor_task_id"))
        .and_then(|v| v.as_str())
        .is_some_and(|t| !t.is_empty());
    let advisor_summary = st
        .and_then(|v| v.get("advisor_summary"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let subtasks: Vec<MaoSubtaskView> = top_subtasks
        .map(|arr| {
            arr.iter()
                .filter_map(|item| serde_json::from_value(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let files: Vec<MaoDeliverableFile> = st
        .and_then(|v| v.get("files"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    Some(MaoDeliverableFile {
                        path: f.get("path")?.as_str()?.to_string(),
                        additions: f.get("additions").and_then(|v| v.as_u64()).unwrap_or(0)
                            as usize,
                        deletions: f.get("deletions").and_then(|v| v.as_u64()).unwrap_or(0)
                            as usize,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let findings: Vec<MaoFinding> = st
        .and_then(|v| v.get("findings"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    Some(MaoFinding {
                        severity: f
                            .get("severity")
                            .and_then(|v| v.as_str())
                            .unwrap_or("medium")
                            .to_string(),
                        location: f
                            .get("location")
                            .and_then(|v| v.as_str())
                            .unwrap_or("workspace")
                            .to_string(),
                        message: f.get("message")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let steps: Vec<MaoStep> = st
        .and_then(|v| v.get("steps"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|step| {
                    let kind = match step
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("coding")
                    {
                        "route" | "plan" => MaoStepKind::Route,
                        "advisor" | "integrate" => MaoStepKind::Advisor,
                        "review" => MaoStepKind::Review,
                        "rework" => MaoStepKind::Rework,
                        "verdict" => MaoStepKind::Verdict,
                        "failover" => MaoStepKind::Failover,
                        "system" => MaoStepKind::System,
                        _ => MaoStepKind::Coding,
                    };
                    let status = match step
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("running")
                    {
                        "completed" | "done" => "completed",
                        "warning" => "warning",
                        "failed" => "failed",
                        "cancelled" => "cancelled",
                        _ => "running",
                    };
                    Some(MaoStep {
                        kind,
                        round: step.get("round").and_then(|v| v.as_u64()).unwrap_or(1) as u8,
                        title: step.get("title")?.as_str()?.to_string(),
                        detail: step
                            .get("detail")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        status,
                        asid: step
                            .get("asid")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        time_ms: step
                            .get("time_ms")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(created_ms),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let updated_ms = steps
        .last()
        .map(|step| step.time_ms)
        .unwrap_or(created_ms)
        .max(created_ms);

    let auto_expand = matches!(phase, MaoPhase::ChangesRequested { .. }) || advisor_running;
    let gw_run = MaoRun {
        id: id.to_string(),
        computer: computer.to_string(),
        goal: goal.clone(),
        cwd,
        coder,
        reviewer,
        coder_asid: coder_asid.clone(),
        reviewer_asid,
        base_commit,
        base_commits,
        round,
        max_rounds,
        phase,
        files,
        coder_summary,
        review_summary,
        findings,
        steps,
        route_decision,
        worker_statuses,
        model_led,
        skip_review,
        advisor_agent,
        advisor_asid,
        advisor_running,
        advisor_summary,
        subtasks,
        expanded: auto_expand,
        created_ms,
        updated_ms,
        rev: revision,
        attention,
        v2: view.map(wire::parse_v2).unwrap_or_default(),
    };

    let rev_pair_if_local = (matches!(gw_run.phase, MaoPhase::Reviewing { .. })
        && gw_run.reviewer.machine.is_none()
        && !gw_run.coder_asid.is_empty())
    .then(|| {
        gw_run
            .reviewer_asid
            .as_ref()
            .filter(|rev_id| !rev_id.is_empty())
            .map(|rev_id| (gw_run.coder_asid.clone(), rev_id.clone()))
    })
    .flatten();

    if !coder_asid.is_empty() {
        if let Some(orig) = st
            .and_then(|v| v.get("original_coder_title"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|t| !t.is_empty() && *t != coder_asid)
        {
            s.orchestration
                .preserved_titles
                .entry(coder_asid.clone())
                .or_insert_with(|| orig.to_string());
        }
    }
    if gw_run.is_active() {
        s.orchestration.dismissed_runs.remove(id);
    }
    if !coder_asid.is_empty() && s.cfg.ui.mao.session_overrides.get(&coder_asid) != Some(&false) {
        s.orchestration.enabled_sessions.insert(coder_asid.clone());
    }

    if let Some(existing) = s.orchestration.runs.iter_mut().find(|r| r.id == id) {
        // A list row from a gateway that predates `attention` carries none; the
        // same revision keeps its own.
        let attention = match gw_run.attention {
            None if revision != 0 && existing.rev == revision => existing.attention.clone(),
            ref fresh => fresh.clone(),
        };
        let was_same_rev = matches!(existing.phase, MaoPhase::Reviewing { .. })
            && existing.reviewer_asid == gw_run.reviewer_asid;
        let entered_decision_phase = matches!(gw_run.phase, MaoPhase::ChangesRequested { .. })
            && std::mem::discriminant(&existing.phase) != std::mem::discriminant(&gw_run.phase);
        // Preserve previously fetched `subtasks` on `GET /api/orchestrations` list syncs
        // (which don't include per-run task trees).
        let merged_subtasks = if top_subtasks.is_some() {
            gw_run.subtasks
        } else {
            existing.subtasks.clone()
        };
        // A list row carries no view; it keeps the one already read.
        let v2 = if view.is_some() {
            gw_run.v2
        } else {
            existing.v2.clone()
        };
        *existing = MaoRun {
            id: existing.id.clone(),
            subtasks: merged_subtasks,
            v2,
            expanded: existing.expanded || entered_decision_phase,
            attention,
            ..gw_run
        };
        let snapshot = existing.clone();
        remember_run_child_contexts(s, &snapshot);
        return Some(if was_same_rev {
            None
        } else {
            rev_pair_if_local
        });
    }

    remember_run_child_contexts(s, &gw_run);
    s.orchestration.runs.push(gw_run);
    Some(rev_pair_if_local)
}
