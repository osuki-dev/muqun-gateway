//! Gateway dispatch, settings sync and run merging.

use super::*;

pub fn is_conversational_query(prompt: &str) -> bool {
    let trimmed = prompt.trim();
    if trimmed.is_empty() || trimmed.len() > 260 {
        return false;
    }
    let lower = trimmed.to_lowercase();
    // Explicit imperative requests to edit/implement/fix should still use MAO.
    const IMPERATIVE_EDIT_HINTS: &[&str] = &[
        "帮我改",
        "帮我修",
        "去改",
        "去修",
        "修复",
        "重构",
        "实现",
        "补齐",
        "补全",
        "加上",
        "新增",
        "删除",
        "替换",
        "优化一下",
        "改造",
        "please fix",
        "can you fix",
        "please implement",
        "please add",
        "please update",
        "please refactor",
    ];
    if IMPERATIVE_EDIT_HINTS.iter().any(|k| lower.contains(k)) {
        return false;
    }
    if trimmed.ends_with('?') || trimmed.ends_with('？') {
        return true;
    }
    const QUERY_PREFIXES: &[&str] = &[
        "你改了什么",
        "改了什么",
        "还差哪些",
        "还有哪些",
        "为什么",
        "怎么",
        "在哪里",
        "在哪",
        "哪里",
        "什么问题",
        "看看",
        "查一下",
        "是不是",
        "会不会",
        "有没有",
        "权限管理做哪里",
        "what ",
        "why ",
        "how ",
        "where ",
        "explain ",
        "which ",
    ];
    QUERY_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p) || lower.contains(p))
}

pub fn gateway_dispatch_available(s: &UiState) -> bool {
    !s.demo && !s.hub_label.is_empty() && !s.hub_label.eq_ignore_ascii_case("demo")
}

fn format_gateway_model_id(model: &ModelRef) -> String {
    if model.provider_id.is_empty() {
        model.model_id.clone()
    } else {
        format!("{}/{}", model.provider_id, model.model_id)
    }
}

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

/// The gateway whose Shepherd settings `cfg.ui.mao` mirrors: this computer's
/// own, whichever computer is shown. Reads, the seed, edits and frames
/// concern it alone; any other gateway is never read, so it is never written,
/// its frames are not taken, and starts there carry the pools.
pub(super) const SETTINGS_GATEWAY: &str = "local";

/// An `orchestration.settings` frame: taken when it is newer than what is
/// held, from a gateway whose settings were read.
pub fn on_gateway_settings(s: &mut UiState, computer: &str, settings: serde_json::Value) {
    let key = crate::config::normalize_active_computer(computer);
    let Some(gateway) = s.orchestration.settings.get_mut(&key) else {
        return;
    };
    if gateway.hear(&settings, false) {
        show_gateway_settings(s, &key);
    }
}

/// Show `computer`'s settings, with the edits it has not answered yet.
fn show_gateway_settings(s: &mut UiState, computer: &str) {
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

/// Read the Shepherd settings when the gateway they live on (re)connects or
/// resyncs.
fn request_settings_read(s: &mut UiState, computer: &str) {
    if crate::config::normalize_active_computer(computer) == SETTINGS_GATEWAY {
        s.orchestration.settings_unsupported = false;
        send_settings(
            s,
            SETTINGS_GATEWAY,
            SettingsTicket::Read,
            crate::hub::OrchestrationRequest::SettingsRead,
        );
    }
}

/// Make sure a read of this computer's gateway settings is on its way (at
/// app start, and for an edit made before they were read).
pub fn ensure_settings_read(s: &mut UiState) {
    let reading = s
        .orchestration
        .settings_tickets
        .values()
        .any(|(computer, kind)| {
            computer == SETTINGS_GATEWAY && matches!(kind, SettingsTicket::Read)
        });
    if !reading {
        request_settings_read(s, SETTINGS_GATEWAY);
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
            let never_written =
                serde_json::json!({"enabled": false, "shepherd_pool": [], "agent_pool": []});
            let gateway = s.orchestration.settings.entry(key.clone()).or_default();
            // Requests are ordered, revisions are not: a read sent before
            // the latest write answer taken knows less than it. A read sent
            // later is applied even with a lower `rev`, which is how a reset
            // gateway database takes effect.
            if number < gateway.written_by || !gateway.hear(&settings, true) {
                return;
            }
            s.orchestration.settings_unsupported = false;
            let mut unread = std::mem::take(&mut s.orchestration.settings_unread);
            if gateway.rev == 0
                && gateway.writing.is_none()
                && serde_json::Value::Object(local.clone()) != never_written
            {
                // A gateway that never had settings takes this computer's,
                // edits made before the read included.
                write_settings(s, &key, local);
                return;
            }
            // Edits made before the read go out on the revision just heard.
            unread.retain(|k, v| gateway.fields.get(k) != Some(v));
            if unread.is_empty() {
                show_gateway_settings(s, &key);
            } else if gateway.writing.is_some() {
                gateway.held.extend(unread);
            } else {
                write_settings(s, &key, unread);
            }
        }
        (SettingsTicket::Read, Err(err)) => {
            // The edits made before the read stay local values.
            s.orchestration.settings_unread.clear();
            // A gateway without the settings keeps the pools in each start.
            if err.unsupported {
                s.orchestration.settings.remove(&key);
                s.orchestration.settings_unsupported = true;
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
                // A gateway that never had settings has nothing to go back
                // to; the next connect offers this computer's again.
                if gateway.rev > 0 {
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

fn build_shepherd_pool_json(s: &UiState) -> Vec<serde_json::Value> {
    build_role_slice_json(&s.cfg.ui.mao.shepherd_pool)
}

fn build_pool_json(s: &UiState) -> Vec<serde_json::Value> {
    build_role_slice_json(&s.cfg.ui.mao.agent_pool)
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
    if !plugin_enabled(s) || !gateway_dispatch_available(s) {
        return false;
    }
    let computer = s.current_computer().to_string();
    if computer.is_empty() || computer == "all" {
        return false;
    }
    let trimmed_cwd = cwd.trim();
    if trimmed_cwd.is_empty() {
        return false;
    }
    let promoted_lead = existing_asid
        .is_none()
        .then(|| resolve_shepherd_lead_for_new_start(s, coder_agent, coder_model))
        .flatten();
    let effective_lead_agent = promoted_lead
        .as_ref()
        .map(|p| p.agent.as_str())
        .unwrap_or(coder_agent);
    let effective_lead_model = match promoted_lead.as_ref() {
        Some(p) => p.model.as_ref(),
        None => coder_model,
    };
    let reviewer = effective_reviewer_for(s, effective_lead_agent, existing_asid);
    ensure_reviewer_catalog(s, &reviewer.agent);
    let max_rounds = effective_max_rounds(s, existing_asid);
    let auto_failover = effective_auto_failover(s, existing_asid);
    let auto_review = effective_auto_review(s, existing_asid);
    let now = now_ms();
    let client_ref = format!("desktop-{token}-{now}");
    let rev_obj = build_reviewer_spec_json(s, &reviewer);
    let shepherd_pool_json = build_shepherd_pool_json(s);
    let pool_json = build_pool_json(s);

    let mut body = serde_json::json!({
        "client_ref": client_ref,
        "goal": prompt,
        "cwd": trimmed_cwd,
        "coordinator": effective_lead_agent,
        "model": effective_lead_model.map(format_gateway_model_id),
        "variant": effective_lead_model.and_then(|m| m.variant.clone()),
        "attachments": attachments,
        "auto_approve": true,
        "reviewer": rev_obj,
        "max_review_rounds": max_rounds,
        "auto_failover": auto_failover,
        "auto_review": auto_review,
    });
    if !computer_ids.is_empty() {
        body["computer_ids"] = serde_json::json!(computer_ids);
    }
    // A gateway holding written Shepherd settings uses its own pools; one at
    // `rev` 0 (not yet seeded, or the seed failed) would use empty ones.
    let gateway_pools = s
        .orchestration
        .settings
        .get(&crate::config::normalize_active_computer(&computer))
        .is_some_and(|gateway| gateway.rev >= 1);
    // Another computer's gateway gets this computer's pools, empty ones too,
    // so its own stored pools never apply; the hub leaves empty pools out
    // for a gateway that keeps none.
    let own_gateway = crate::config::normalize_active_computer(&computer) == SETTINGS_GATEWAY;
    if !gateway_pools && (!own_gateway || !shepherd_pool_json.is_empty()) {
        body["shepherd_pool"] = serde_json::Value::Array(shepherd_pool_json);
    }
    if !gateway_pools && (!own_gateway || !pool_json.is_empty()) {
        body["agent_pool"] = serde_json::Value::Array(pool_json);
    }
    if let Some(mode) = coder_mode {
        body["mode"] = serde_json::json!(mode);
    }
    if let Some(asid) = existing_asid {
        preserve_session_title(s, asid);
        body["asid"] = serde_json::json!(asid);
    }

    let ticket = s.next_token;
    s.next_token += 1;
    s.orchestration
        .gateway_start_tokens
        .insert(ticket, (pending_or_asid.to_string(), token));
    s.orchestration
        .enabled_sessions
        .insert(pending_or_asid.to_string());
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: crate::hub::OrchestrationRequest::Start(body),
    });
    true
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

fn adopt_gateway_coder_session(
    s: &mut UiState,
    pending_asid: &str,
    token: u64,
    real_asid: &str,
    agent_id: &str,
    dir: Option<String>,
    goal: Option<&str>,
) {
    let switched_to_new_session = pending_asid.starts_with("new-") || real_asid != pending_asid;
    if switched_to_new_session {
        let title = goal
            .map(|g| concise_excerpt(g, 40))
            .unwrap_or_else(|| agent_id.to_string());
        if s.session_by_id(real_asid).is_none() {
            if let Ok(stub) = serde_json::from_value(serde_json::json!({
                "asid": real_asid,
                "agent_id": agent_id,
                "title": title,
                "directory": dir,
                "status": "busy",
                "updated_ms": now_ms(),
            })) {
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

pub fn on_gateway_orchestration(
    s: &mut UiState,
    computer: &str,
    ticket: u64,
    result: Result<serde_json::Value, crate::hub::OrchestrationError>,
) {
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
    let pending_start = s.orchestration.gateway_start_tokens.remove(&ticket);
    let payload = match result {
        Ok(payload) => payload,
        Err(err) => {
            if let Some((pending_asid, token)) = pending_start {
                s.echo_submitted(token, false);
                if s.pending_start.as_ref().is_some_and(|(_, t)| *t == token) {
                    s.pending_start = None;
                }
                if pending_asid.starts_with("new-") {
                    s.sessions.retain(|item| item.asid.0 != pending_asid);
                }
                s.notify(
                    ToastLevel::Error,
                    tr(s.cfg.general.language, "Failed to start orchestration"),
                    Some(err.message),
                );
            }
            return;
        }
    };
    let computer = if computer.is_empty() || computer == "self" {
        "local"
    } else {
        computer
    };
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
        if let Some(ref id) = run_id {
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
            adopt_gateway_coder_session(s, &pending_asid, token, &real_asid, &agent_id, dir, goal);
        } else {
            // Gateway accepted the orchestration request, even if the coder session
            // binding is not yet in this response (e.g. LocalHub or async binding).
            s.echo_submitted(token, true);
            s.echo_rows(&pending_asid);
            s.status = "Running…".into();
            if let Some(id) = run_id {
                s.orchestration
                    .pending_start_runs
                    .insert(id.clone(), (pending_asid, token));
                if !runs_arrive_live(s) {
                    request_gateway_read(s, &id);
                }
            }
            s.sync_watch();
        }
    }

    // Complete deferred session adoption for accepted starts once a subsequent Read/List
    // delivers the canonical coder_asid.
    struct DeferredCoderAdoption {
        run_id: String,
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
        if s.orchestration.selected_run.is_none() {
            s.orchestration.selected_run = s.orchestration.runs.last().map(|r| r.id.clone());
        }
        s.sync_watch();
        persist_runs(s);
    }
}

fn parse_gateway_model(model: Option<&str>, variant: Option<&str>) -> Option<ModelRef> {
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
            if let Some(info) = s.sessions.iter_mut().find(|i| i.asid.0 == coder_asid) {
                info.title = s
                    .orchestration
                    .preserved_titles
                    .get(&coder_asid)
                    .cloned()
                    .unwrap_or_else(|| orig.to_string());
            }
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
