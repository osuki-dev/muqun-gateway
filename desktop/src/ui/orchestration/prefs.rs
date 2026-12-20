//! Model scoring, MAO prefs, toggles and slot config.

use super::*;

#[cfg(test)]
fn cheap_model_score(id: &str, name: &str) -> u8 {
    let hay = format!("{} {}", id.to_ascii_lowercase(), name.to_ascii_lowercase());
    if hay.contains("nano") {
        0
    } else if has_mini_word(&hay)
        || hay.contains("haiku")
        || hay.contains("flash")
        || hay.contains("5.6-luna")
    {
        1
    } else if hay.contains("lite")
        || hay.contains("small")
        || hay.contains("deepseek")
        || hay.contains("luna")
    {
        2
    } else if hay.contains("terra") || hay.contains("sonnet") || hay.contains("codex") {
        3
    } else if hay.contains("sol") {
        4
    } else if hay.contains("astra")
        || hay.contains("opus")
        || hay.contains("pro")
        || hay.contains("max")
    {
        5
    } else {
        4
    }
}

#[cfg(test)]
pub fn preferred_cheap_model(s: &UiState, agent_id: &str) -> Option<ModelRef> {
    let mut options = model_options(s, agent_id);
    if options.is_empty() {
        return None;
    }
    options.sort_by_key(|(_, id, name, _)| cheap_model_score(id, name));
    let (provider_id, model_id, _, variants) = options.into_iter().next()?;
    let variant = ["low", "minimal", "medium"]
        .into_iter()
        .find(|tier| variants.iter().any(|v| v.eq_ignore_ascii_case(tier)))
        .map(|s| s.to_string())
        .or_else(|| variants.first().cloned());
    Some(ModelRef {
        provider_id,
        model_id,
        variant,
    })
}

fn strong_reviewer_model_score(id: &str, name: &str) -> u8 {
    let hay = format!("{} {}", id.to_ascii_lowercase(), name.to_ascii_lowercase());
    let is_mini = has_mini_word(&hay);
    let is_light = hay.contains("nano")
        || is_mini
        || hay.contains("haiku")
        || hay.contains("flash")
        || hay.contains("lite")
        || hay.contains("small")
        || hay.contains("spark");
    if hay.contains("nano") {
        6
    } else if is_mini || hay.contains("haiku") || hay.contains("flash") {
        5
    } else if is_light || hay.contains("luna") {
        4
    } else if hay.contains("astra")
        || hay.contains("carbon")
        || hay.contains("opus")
        || hay.contains("fable")
        || hay.contains("orchestrator")
        || hay.contains("v4-pro")
        || hay.contains("gpt-5.4")
        || hay.contains("gpt-5.3")
        || hay.contains("gpt-5.2")
        || hay.contains("o3")
    {
        0
    } else if hay.contains("sol")
        || hay.contains("gpt-6")
        || hay.contains("codex")
        || hay.contains("pro")
        || hay.contains("max")
        || hay.contains("sonnet")
        || hay.contains("gpt-5")
    {
        1
    } else if hay.contains("terra") || hay.contains("reasoner") || hay.contains("r1") {
        2
    } else {
        3
    }
}

fn fast_worker_model_score(id: &str, name: &str) -> u8 {
    let hay = format!("{} {}", id.to_ascii_lowercase(), name.to_ascii_lowercase());
    if hay.contains("flash") || hay.contains("free") {
        0
    } else if hay.contains("6-luna") || hay.contains("luna") || hay.contains("haiku") {
        1
    } else if hay.contains("fast") || has_mini_word(&hay) || hay.contains("lite") {
        2
    } else if hay.contains("sonnet") || hay.contains("terra") || hay.contains("step") {
        3
    } else {
        4
    }
}

pub fn preferred_fast_worker_model(s: &UiState, agent_id: &str) -> Option<ModelRef> {
    let mut options = model_options(s, agent_id);
    if options.is_empty() {
        return None;
    }
    options.sort_by_key(|(_, id, name, _)| fast_worker_model_score(id, name));
    let (provider_id, model_id, _, variants) = options.into_iter().next()?;
    let variant = ["medium", "low"]
        .into_iter()
        .find(|tier| variants.iter().any(|v| v.eq_ignore_ascii_case(tier)))
        .map(|s| s.to_string());
    Some(ModelRef {
        provider_id,
        model_id,
        variant,
    })
}

/// Default Reviewer/Auditor model when the user has not explicitly picked a model:
/// prefers the strongest reasoning/auditing model in the catalog with `high` effort.
pub fn preferred_strong_reviewer_model(s: &UiState, agent_id: &str) -> Option<ModelRef> {
    let mut options = model_options(s, agent_id);
    if options.is_empty() {
        return None;
    }
    options.sort_by_key(|(_, id, name, _)| strong_reviewer_model_score(id, name));
    let (provider_id, model_id, _, variants) = options.into_iter().next()?;
    let variant = ["high", "xhigh", "max", "medium"]
        .into_iter()
        .find(|tier| variants.iter().any(|v| v.eq_ignore_ascii_case(tier)))
        .map(|s| s.to_string())
        .or_else(|| variants.last().cloned());
    Some(ModelRef {
        provider_id,
        model_id,
        variant,
    })
}

pub(super) fn model_options(
    s: &UiState,
    agent_id: &str,
) -> Vec<(String, String, String, Vec<String>)> {
    if let Some(view) = catalog_for_agent(s, agent_id) {
        let mut out = Vec::new();
        for (provider, model_id, display) in composer::catalog_models(view) {
            let model_ref = ModelRef {
                provider_id: provider.clone(),
                model_id: model_id.clone(),
                variant: None,
            };
            let mut variants: Vec<String> = catalog_model_info(view, &model_ref)
                .and_then(|info| info.variants.as_ref())
                .map(|list| list.iter().map(|v| v.id.clone()).collect())
                .unwrap_or_default();
            order_efforts(&mut variants, |v| Some(v.as_str()));
            out.push((provider, model_id, display, variants));
        }
        if !out.is_empty() {
            return out;
        }
    }

    s.agents
        .iter()
        .find(|a| a.id == agent_id)
        .map(|a| {
            a.models
                .iter()
                .map(|m| {
                    let mut tiers = m.reasoning_effort_tiers.clone();
                    order_efforts(&mut tiers, |v| Some(v.as_str()));
                    let name = if m.name.trim().is_empty() {
                        readable_catalog_id(&m.id)
                    } else {
                        m.name.clone()
                    };
                    (m.provider_id.clone(), m.id.clone(), name, tiers)
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn resolved_reviewer_model<'a>(
    s: &'a UiState,
    role: &'a MaoRole,
) -> (Option<ModelRef>, Option<&'a str>) {
    if let Some(m) = &role.model {
        if model_in_options(s, &role.agent, &m.model_id) {
            let display = catalog_for_agent(s, &role.agent)
                .and_then(|v| catalog_model_info(v, m))
                .map(|i| i.name.as_str());
            return (Some(m.clone()), display);
        }
    }
    if let Some(strong) = preferred_strong_reviewer_model(s, &role.agent) {
        let display = catalog_for_agent(s, &role.agent)
            .and_then(|v| catalog_model_info(v, &strong))
            .map(|i| i.name.as_str());
        return (Some(strong), display);
    }
    if let Some(view) = catalog_for_agent(s, &role.agent) {
        if let Some(def) = view.catalog.defaults.model.as_ref() {
            let display = catalog_model_info(view, def).map(|i| i.name.as_str());
            return (Some(def.clone()), display);
        }
    }
    (None, None)
}

pub(super) fn variants_for_model(
    s: &UiState,
    agent_id: &str,
    model: Option<&ModelRef>,
) -> Vec<String> {
    let Some(m) = model else {
        return Vec::new();
    };
    if let Some(view) = catalog_for_agent(s, agent_id) {
        if let Some(info) = catalog_model_info(view, m) {
            let mut variants: Vec<String> = info
                .variants
                .as_ref()
                .map(|list| list.iter().map(|v| v.id.clone()).collect())
                .unwrap_or_default();
            order_efforts(&mut variants, |v| Some(v.as_str()));
            return variants;
        }
    }
    let mut tiers = s
        .agents
        .iter()
        .find(|a| a.id == agent_id)
        .and_then(|a| {
            a.models.iter().find(|entry| {
                entry.id == m.model_id || bare_catalog_id(&entry.id) == bare_catalog_id(&m.model_id)
            })
        })
        .map(|entry| entry.reasoning_effort_tiers.clone())
        .unwrap_or_default();
    order_efforts(&mut tiers, |v| Some(v.as_str()));
    tiers
}

/// Save an edit of the MAO preferences. A change of the switch or a pool is
/// also written to the gateway whose settings are shown (the shown
/// computer's, or this computer's while the shown one keeps none), one write
/// at a time; the edit shows at once.
pub(super) fn save_mao_prefs(s: &mut UiState, prefs: MaoPrefs) {
    let shown = settings_body(&s.cfg.ui.mao);
    let mut changed = settings_body(&prefs);
    changed.retain(|key, value| shown.get(key) != Some(value));
    if s.cfg.ui.mao.shepherd_pool != prefs.shepherd_pool || (!s.cfg.ui.mao.enabled && prefs.enabled)
    {
        s.start_agent_explicit = false;
        s.start_model_explicit = false;
    }
    store_mao_prefs(s, prefs);
    if changed.is_empty() {
        return;
    }
    let target = settings_gateway(s);
    if s.orchestration.settings.contains_key(&target) {
        send_settings_edit(s, &target, changed);
    } else if !s.orchestration.settings_unsupported.contains(&target) {
        // Not read yet: keep the edit for the read's answer.
        s.orchestration
            .settings_unread
            .entry(target)
            .or_default()
            .extend(changed);
        ensure_settings_read(s);
    }
}

/// Write `changed` to `computer`'s gateway, or hold it until the write in
/// flight is answered.
pub(super) fn send_settings_edit(s: &mut UiState, computer: &str, changed: SettingsFields) {
    let Some(gateway) = s.orchestration.settings.get_mut(computer) else {
        return;
    };
    if gateway.writing.is_some() {
        gateway.held.extend(changed);
    } else {
        write_settings(s, computer, changed);
    }
}

/// Send `changed` to `computer`'s gateway as the one write in flight, based
/// on the revision held.
pub(super) fn write_settings(s: &mut UiState, computer: &str, changed: SettingsFields) {
    let Some(gateway) = s.orchestration.settings.get_mut(computer) else {
        return;
    };
    let mut body = changed.clone();
    body.insert("base_rev".into(), serde_json::json!(gateway.rev));
    gateway.writing = Some(changed);
    send_settings(
        s,
        computer,
        SettingsTicket::Write,
        crate::hub::OrchestrationRequest::SettingsWrite(serde_json::Value::Object(body)),
    );
}

/// The switch and pools as the gateway's Shepherd settings carry them.
pub(super) fn settings_body(prefs: &MaoPrefs) -> SettingsFields {
    let mut body = serde_json::Map::new();
    body.insert("enabled".into(), serde_json::json!(prefs.enabled));
    body.insert(
        "shepherd_pool".into(),
        serde_json::Value::Array(build_role_slice_json(&prefs.shepherd_pool)),
    );
    body.insert(
        "agent_pool".into(),
        serde_json::Value::Array(build_role_slice_json(&prefs.agent_pool)),
    );
    body
}

/// Send a settings request to `computer`'s gateway, whichever computer is
/// shown; its answer is matched back to `computer`.
pub(super) fn send_settings(
    s: &mut UiState,
    computer: &str,
    ticket_kind: SettingsTicket,
    request: crate::hub::OrchestrationRequest,
) {
    let ticket = s.next_token;
    s.next_token += 1;
    s.orchestration
        .settings_tickets
        .insert(ticket, (computer.to_string(), ticket_kind));
    s.send(Command::Orchestration {
        computer: computer.to_string(),
        ticket,
        request,
    });
}

/// Keep `prefs` locally, without telling the gateway.
pub(super) fn store_mao_prefs(s: &mut UiState, prefs: MaoPrefs) {
    let sync_start = s.cfg.ui.mao.shepherd_pool != prefs.shepherd_pool
        || (!s.cfg.ui.mao.enabled && prefs.enabled);
    s.edit(ConfigEdit::Mao(prefs));
    if sync_start && is_start_enabled(s) && !s.start_agent_explicit && !s.start_model_explicit {
        if let Some(lead) = first_healthy_shepherd_entry(s) {
            let agent_changed = !s.start_agent.eq_ignore_ascii_case(&lead.agent);
            if agent_changed {
                if !s.start_cwd_explicit {
                    s.start_cwd = rune::TextEdit::new(
                        s.start_default_directory(&lead.agent).display().to_string(),
                    );
                }
                s.completions.clear();
                s.send(Command::LoadProjects {
                    agent: lead.agent.clone(),
                });
                s.start_agent = lead.agent.clone();
                s.start_mode = None;
                s.start_catalog = None;
                s.refresh_start_catalog();
            }
            s.start_model = lead.model;
        }
    }
}

/// Whether the built-in MAO plugin is enabled in Settings → Plugins.
pub fn plugin_enabled(s: &UiState) -> bool {
    crate::plugin::is_enabled("mao", &s.cfg.plugins_disabled)
}

/// Whether global MAO orchestration is active on Start/Home.
pub fn is_start_enabled(s: &UiState) -> bool {
    plugin_enabled(s) && s.cfg.ui.mao.enabled
}

pub fn is_session_mao_enabled(s: &UiState, asid: &str) -> bool {
    if !plugin_enabled(s) {
        return false;
    }
    match s.cfg.ui.mao.session_overrides.get(asid) {
        Some(&on) => on,
        None => s.orchestration.is_session_enabled(asid),
    }
}

/// Change the switch of `asid` here: kept locally, and sent to the gateway
/// of its computer when that gateway keeps switches.
pub(super) fn set_session_mao_override(s: &mut UiState, asid: &str, enabled: bool) {
    if asid.is_empty() || asid.starts_with("new-") {
        return;
    }
    keep_session_switch(s, asid, enabled);
    write_session_switch(s, asid, enabled);
}

/// A switch value heard from a gateway: kept locally, never sent back.
pub(super) fn store_session_switch(s: &mut UiState, asid: &str, enabled: bool) {
    if asid.is_empty() || asid.starts_with("new-") {
        return;
    }
    if enabled {
        s.orchestration.enabled_sessions.insert(asid.to_string());
    } else {
        s.orchestration.enabled_sessions.remove(asid);
    }
    if s.cfg.ui.mao.session_overrides.get(asid) != Some(&enabled) {
        keep_session_switch(s, asid, enabled);
    }
}

/// The local copy of the per-session switches: the value for a gateway that
/// keeps none, and for when the gateway cannot be reached.
fn keep_session_switch(s: &mut UiState, asid: &str, enabled: bool) {
    let mut next = s.cfg.ui.mao.clone();
    next.session_overrides.insert(asid.to_string(), enabled);
    while next.session_overrides.len() > 256 {
        let Some(oldest) = next
            .session_overrides
            .keys()
            .find(|k| k.as_str() != asid)
            .cloned()
        else {
            break;
        };
        next.session_overrides.remove(&oldest);
    }
    save_mao_prefs(s, next);
}

pub fn is_slot_enabled(s: &UiState, slot: Slot) -> bool {
    match slot {
        Slot::Start => is_start_enabled(s),
        Slot::Session => s
            .selected
            .as_deref()
            .is_some_and(|asid| is_session_mao_enabled(s, asid)),
    }
}

pub(super) fn toggle_enabled(s: &mut UiState, slot: Slot) {
    match slot {
        Slot::Start => {
            let mut next = s.cfg.ui.mao.clone();
            next.enabled = !next.enabled;
            save_mao_prefs(s, next);
        }
        Slot::Session => {
            let Some(asid) = s.selected.clone() else {
                return;
            };
            let next_on = !is_session_mao_enabled(s, &asid);
            if next_on {
                s.orchestration.enabled_sessions.insert(asid.clone());
                set_session_mao_override(s, &asid, true);
                if !asid.starts_with("new-") {
                    s.auto_approve.insert(asid.clone(), true);
                    s.send(Command::Compose(
                        crate::model::compose::ComposeCommand::SetAutoApprove {
                            asid: AgentSessionId(asid),
                            enabled: true,
                        },
                    ));
                }
            } else {
                s.orchestration.enabled_sessions.remove(&asid);
                set_session_mao_override(s, &asid, false);
            }
        }
    }
}

pub(super) fn open_shepherd_model_picker(s: &mut UiState, kind: OpenMenu, agent_id: &str) {
    ensure_reviewer_catalog(s, agent_id);
    s.model_query = TextEdit::new("");
    s.model_picker.reset();
    s.menu = Some(kind);
}

pub fn preserve_session_title(s: &mut UiState, asid: &str) {
    if asid.is_empty()
        || asid.starts_with("new-")
        || s.orchestration.preserved_titles.contains_key(asid)
    {
        return;
    }
    if let Some(title) = s
        .session_by_id(asid)
        .map(|info| info.title.trim().to_string())
        .filter(|t| {
            !t.is_empty() && t != asid && !t.starts_with("[Shepherd ") && !t.starts_with("[MAO ")
        })
    {
        s.orchestration
            .preserved_titles
            .insert(asid.to_string(), title);
    }
}

pub fn on_user_renamed_session(s: &mut UiState, asid: &str, title: &str) {
    let trimmed = title.trim();
    if !trimmed.is_empty() && s.orchestration.preserved_titles.contains_key(asid) {
        s.orchestration
            .preserved_titles
            .insert(asid.to_string(), trimmed.to_string());
    }
}
