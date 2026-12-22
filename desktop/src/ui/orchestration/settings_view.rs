//! Settings card and agent pool tiers.

use super::*;

#[derive(Clone, Copy)]
enum PoolScope {
    Global,
    Run,
}
impl PoolScope {
    fn prefs(self, s: &UiState) -> Option<&MaoPrefs> {
        match self {
            Self::Global => Some(&s.cfg.ui.mao),
            Self::Run => s
                .orchestration
                .pool_editor
                .as_ref()
                .map(|editor| &editor.prefs),
        }
    }

    fn save(self, s: &mut UiState, prefs: MaoPrefs) {
        match self {
            Self::Global => save_mao_prefs(s, prefs),
            Self::Run => {
                if let Some(editor) = s.orchestration.pool_editor.as_mut() {
                    editor.prefs = prefs;
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolTier {
    Shepherd,
    Worker,
}

impl PoolTier {
    fn slice(self, prefs: &MaoPrefs) -> &[MaoRoleConfig] {
        match self {
            Self::Shepherd => &prefs.shepherd_pool,
            Self::Worker => &prefs.agent_pool,
        }
    }

    fn vec_mut(self, prefs: &mut MaoPrefs) -> &mut Vec<MaoRoleConfig> {
        match self {
            Self::Shepherd => &mut prefs.shepherd_pool,
            Self::Worker => &mut prefs.agent_pool,
        }
    }

    fn menu_variant(self) -> OpenMenu {
        match self {
            Self::Shepherd => OpenMenu::MaoShepherdPoolAdd,
            Self::Worker => OpenMenu::MaoPoolAdd,
        }
    }

    fn key_prefix(self) -> &'static str {
        match self {
            Self::Shepherd => "settings-mao-shepherd-pool",
            Self::Worker => "settings-mao-pool",
        }
    }
}

fn add_tier_pool_entry(s: &mut UiState, scope: PoolScope, tier: PoolTier, entry: MaoRoleConfig) {
    let Some(mut next) = scope.prefs(s).cloned() else {
        return;
    };
    let list = tier.vec_mut(&mut next);
    let already_exists = list.iter().any(|item| {
        item.agent == entry.agent && item.model == entry.model && item.machine == entry.machine
    });
    if !already_exists && list.len() < 12 {
        list.push(entry);
        scope.save(s, next);
    }
    s.menu = None;
}

fn import_connected_agents_to_pool(s: &mut UiState, scope: PoolScope) {
    let candidates: Vec<String> = usable_agents(s).into_iter().map(|a| a.id).collect();
    if candidates.is_empty() {
        return;
    }
    let Some(mut next) = scope.prefs(s).cloned() else {
        return;
    };
    for id in candidates {
        if next.agent_pool.len() >= 12 {
            break;
        }
        if !next.agent_pool.iter().any(|item| item.agent == id) {
            next.agent_pool.push(MaoRoleConfig {
                agent: id,
                model: None,
                machine: None,
            });
        }
    }
    scope.save(s, next);
}

/// Intelligently builds the two-tier `shepherd_pool` (strong lead & self-review)
/// and `agent_pool` (fast Bots & linked fleet) from connected healthy agents,
/// live quota telemetry, and model catalogs.
pub fn apply_recommended_shepherd_pools(s: &mut UiState) {
    let usable = usable_agents(s);
    if usable.is_empty() {
        return;
    }
    let is_healthy_for = |agent_id: &str, min_pct: f64| -> bool {
        if !usable.iter().any(|a| a.id.eq_ignore_ascii_case(agent_id)) {
            return false;
        }
        if agent_limits_exhausted(s, agent_id, None).is_some() {
            return false;
        }
        match agent_min_remaining_pct(s, agent_id, None) {
            Some(pct) => pct >= min_pct,
            None => true,
        }
    };

    let mut shepherd_pool: Vec<MaoRoleConfig> = Vec::new();
    for candidate in ["antigravity", "codex", "claude", "deepseek", "pi"] {
        if !is_healthy_for(candidate, 10.0) || shepherd_pool.len() >= 6 {
            continue;
        }
        let model = preferred_strong_reviewer_model(s, candidate);
        shepherd_pool.push(MaoRoleConfig {
            agent: candidate.to_string(),
            model,
            machine: None,
        });
    }
    // Sort Shepherd Pool so higher known remaining quota leads when both are strong.
    shepherd_pool.sort_by(|a, b| {
        let pa = agent_min_remaining_pct(s, &a.agent, a.model.as_ref()).unwrap_or(65.0);
        let pb = agent_min_remaining_pct(s, &b.agent, b.model.as_ref()).unwrap_or(65.0);
        pb.partial_cmp(&pa).unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut worker_pool: Vec<MaoRoleConfig> = Vec::new();
    for candidate in [
        "opencode",
        "deepseek",
        "antigravity",
        "codex",
        "grok",
        "copilot",
    ] {
        if !is_healthy_for(candidate, 12.0) || worker_pool.len() >= 8 {
            continue;
        }
        let model = preferred_fast_worker_model(s, candidate);
        worker_pool.push(MaoRoleConfig {
            agent: candidate.to_string(),
            model,
            machine: None,
        });
    }
    // Append a cross-machine Bot slot on the first reachable linked peer (e.g. `@mini`).
    if let Some(peer) = s
        .peers
        .iter()
        .find(|p| !p.current && !p.name.trim().is_empty())
    {
        for remote_agent in ["antigravity", "claude", "grok"] {
            if usable
                .iter()
                .any(|a| a.id.eq_ignore_ascii_case(remote_agent))
            {
                worker_pool.push(MaoRoleConfig {
                    agent: remote_agent.to_string(),
                    model: None,
                    machine: Some(peer.name.clone()),
                });
                break;
            }
        }
    }

    let mut next = s.cfg.ui.mao.clone();
    next.enabled = true;
    next.auto_failover = true;
    next.auto_review = false;
    if !shepherd_pool.is_empty() {
        if let Some(first_strong) = shepherd_pool.first() {
            next.reviewer = Some(first_strong.clone());
        }
        next.shepherd_pool = shepherd_pool;
    }
    if !worker_pool.is_empty() {
        next.agent_pool = worker_pool;
    }
    save_mao_prefs(s, next);
    let lang = s.cfg.general.language;
    s.notify(
        ToastLevel::Info,
        tr(lang, "Applied recommended Shepherd & Bot pools"),
        None,
    );
}

fn move_tier_pool_entry(
    s: &mut UiState,
    scope: PoolScope,
    tier: PoolTier,
    idx: usize,
    delta: isize,
) {
    let Some(mut next) = scope.prefs(s).cloned() else {
        return;
    };
    let list = tier.vec_mut(&mut next);
    let target = idx as isize + delta;
    if idx < list.len() && target >= 0 && (target as usize) < list.len() {
        list.swap(idx, target as usize);
        scope.save(s, next);
    }
}

fn remove_tier_pool_entry(s: &mut UiState, scope: PoolScope, tier: PoolTier, idx: usize) {
    let Some(mut next) = scope.prefs(s).cloned() else {
        return;
    };
    let list = tier.vec_mut(&mut next);
    if idx < list.len() {
        list.remove(idx);
        scope.save(s, next);
    }
}

fn agent_supports_remote_peer_session(agent: &str) -> bool {
    matches!(
        agent.trim().to_ascii_lowercase().as_str(),
        "claude" | "grok" | "cursor" | "antigravity" | "copilot" | "qoder" | "fx"
    )
}

fn cycle_pool_entry_machine(s: &mut UiState, scope: PoolScope, idx: usize) {
    let remote_names: Vec<String> = s
        .peers
        .iter()
        .filter(|p| !p.current && !p.name.trim().is_empty())
        .map(|p| p.name.clone())
        .collect();
    if remote_names.is_empty() {
        return;
    }
    let Some(mut next) = scope.prefs(s).cloned() else {
        return;
    };
    let Some(slot) = next.agent_pool.get_mut(idx) else {
        return;
    };
    if !agent_supports_remote_peer_session(&slot.agent) {
        slot.machine = None;
        scope.save(s, next);
        s.notify(
            ToastLevel::Info,
            tr(
                s.cfg.general.language,
                "Remote computer sessions require Claude, Cursor, Antigravity, Copilot, Qoder, or FX",
            ),
            None,
        );
        return;
    }
    slot.machine = match slot.machine.as_deref() {
        None => remote_names.first().cloned(),
        Some(cur) => {
            let pos = remote_names.iter().position(|n| n == cur);
            match pos {
                Some(p) if p + 1 < remote_names.len() => Some(remote_names[p + 1].clone()),
                _ => None,
            }
        }
    };
    scope.save(s, next);
}

fn default_tier_variant_for(
    s: &UiState,
    tier: PoolTier,
    agent_id: &str,
    provider_id: &str,
    model_id: &str,
) -> Option<String> {
    let probe = ModelRef {
        provider_id: provider_id.to_string(),
        model_id: model_id.to_string(),
        variant: None,
    };
    let variants = variants_for_model(s, agent_id, Some(&probe));
    if variants.is_empty() {
        return None;
    }
    let prefs: &[&str] = match tier {
        PoolTier::Shepherd => &["high", "xhigh", "max", "medium"],
        PoolTier::Worker => &["medium", "low"],
    };
    prefs
        .iter()
        .find(|want| variants.iter().any(|v| v.eq_ignore_ascii_case(want)))
        .map(|s| s.to_string())
        .or_else(|| match tier {
            PoolTier::Shepherd => variants.last().cloned(),
            PoolTier::Worker => variants.first().cloned(),
        })
}

fn update_tier_pool_entry_model(
    s: &mut UiState,
    scope: PoolScope,
    tier: PoolTier,
    idx: usize,
    model: Option<ModelRef>,
) {
    let Some(mut next) = scope.prefs(s).cloned() else {
        return;
    };
    if let Some(slot) = tier.vec_mut(&mut next).get_mut(idx) {
        slot.model = model;
        scope.save(s, next);
    }
}

fn update_tier_pool_entry_agent(
    s: &mut UiState,
    scope: PoolScope,
    tier: PoolTier,
    idx: usize,
    agent_id: String,
) {
    ensure_reviewer_catalog(s, &agent_id);
    let recommended = match tier {
        PoolTier::Shepherd => preferred_strong_reviewer_model(s, &agent_id),
        PoolTier::Worker => preferred_fast_worker_model(s, &agent_id),
    };
    let Some(mut next) = scope.prefs(s).cloned() else {
        return;
    };
    if let Some(slot) = tier.vec_mut(&mut next).get_mut(idx) {
        slot.agent = agent_id;
        slot.model = recommended;
        if slot.machine.is_some() && !agent_supports_remote_peer_session(&slot.agent) {
            slot.machine = None;
        }
        scope.save(s, next);
    }
}

fn tier_pool_add_menu(
    s: &UiState,
    scope: PoolScope,
    k: &Kit,
    layer: &mut Vec<El>,
    tier: PoolTier,
    button_label: &'static str,
) -> El {
    let language = s.cfg.general.language;
    let menu_var = tier.menu_variant();
    let open = s.menu == Some(menu_var);
    let prefix = tier.key_prefix();

    let usable = usable_agents(s);
    let agent_choices: Vec<(String, String)> = usable
        .iter()
        .map(|a| (a.id.clone(), s.agent_name(&a.id)))
        .collect();
    let active_agent = s
        .orchestration
        .pool_add_agent
        .as_deref()
        .filter(|id| usable.iter().any(|a| a.id == *id))
        .map(str::to_string)
        .or_else(|| usable.first().map(|a| a.id.clone()))
        .unwrap_or_else(|| s.start_agent.clone());
    let active_agent_name = s.agent_name(&active_agent);

    let trigger = Button::new(tr_ref(language, button_label))
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .expanded(open)
        .on_press(move |s: &mut UiState| {
            if open {
                s.menu = None;
            } else {
                let first = usable_agents(s)
                    .first()
                    .map(|a| a.id.clone())
                    .unwrap_or_else(|| s.start_agent.clone());
                s.orchestration.pool_add_agent = Some(first.clone());
                open_shepherd_model_picker(s, tier.menu_variant(), &first);
            }
        })
        .build(k)
        .key(format!("{prefix}-add-btn"));

    let preview_model = match tier {
        PoolTier::Shepherd => preferred_strong_reviewer_model(s, &active_agent),
        PoolTier::Worker => preferred_fast_worker_model(s, &active_agent),
    };
    let disc_models = s
        .agents
        .iter()
        .find(|a| a.id == active_agent)
        .map(|a| a.models.as_slice())
        .unwrap_or(&[]);
    let catalog = catalog_for_agent(s, &active_agent).map(|arc| arc.as_ref());
    let picker_key = format!("{prefix}-add-picker");
    let agent_for_default = active_agent.clone();
    let agent_for_model = active_agent.clone();
    let agent_for_variant = active_agent.clone();

    super::model_picker::role_popup(
        s,
        k,
        layer,
        super::model_picker::RolePickerSpec {
            key: &picker_key,
            title: tr_ref(language, "Select model"),
            trigger,
            open,
            preferred_side: rune::Side::Bottom,
            agent_id: &active_agent,
            agent_name: &active_agent_name,
            agents: &agent_choices,
            catalog,
            discovery_models: disc_models,
            current: preview_model.as_ref(),
            allow_agent_default: true,
            agent_default_selected: false,
            toggle_active_variant: false,
        },
        move |s, aid| {
            ensure_reviewer_catalog(s, &aid);
            s.orchestration.pool_add_agent = Some(aid);
            s.menu = Some(tier.menu_variant());
        },
        move |s| {
            add_tier_pool_entry(
                s,
                scope,
                tier,
                MaoRoleConfig {
                    agent: agent_for_default.clone(),
                    model: None,
                    machine: None,
                },
            );
        },
        move |s, provider_id, model_id| {
            let variant =
                default_tier_variant_for(s, tier, &agent_for_model, &provider_id, &model_id);
            add_tier_pool_entry(
                s,
                scope,
                tier,
                MaoRoleConfig {
                    agent: agent_for_model.clone(),
                    model: Some(ModelRef {
                        provider_id,
                        model_id,
                        variant,
                    }),
                    machine: None,
                },
            );
        },
        move |s, provider_id, model_id, variant| {
            add_tier_pool_entry(
                s,
                scope,
                tier,
                MaoRoleConfig {
                    agent: agent_for_variant.clone(),
                    model: Some(ModelRef {
                        provider_id,
                        model_id,
                        variant,
                    }),
                    machine: None,
                },
            );
        },
    )
}

fn build_pool_tier_rows(
    s: &UiState,
    scope: PoolScope,
    k: &Kit,
    layer: &mut Vec<El>,
    tier: PoolTier,
    empty_hint: &'static str,
    allow_machine_cycle: bool,
) -> El {
    let language = s.cfg.general.language;
    let Some(prefs) = scope.prefs(s) else {
        return col();
    };
    let entries = tier.slice(prefs);
    let prefix = tier.key_prefix();
    let is_shepherd = tier == PoolTier::Shepherd;
    let mut pool_list = col().w_full().gap(6.0);

    if entries.is_empty() {
        let mut empty_row = row()
            .w_full()
            .px(10.0)
            .py(8.0)
            .gap(8.0)
            .center_y()
            .flex_wrap()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(
                text(tr_ref(language, empty_hint))
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .wrap()
                    .grow(1.0)
                    .min_w(180.0),
            );
        if tier == PoolTier::Worker {
            empty_row = empty_row.child(
                Button::new(tr_ref(language, "Import connected agents"))
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| import_connected_agents_to_pool(s, scope))
                    .build(k)
                    .key("settings-mao-pool-import"),
            );
        }
        return pool_list.child(empty_row);
    }

    let total = entries.len();
    let usable = usable_agents(s);
    let agent_choices: Vec<(String, String)> = usable
        .iter()
        .map(|a| (a.id.clone(), s.agent_name(&a.id)))
        .collect();
    let latest_candidates: &[MaoCandidateStatus] = match tier {
        PoolTier::Shepherd => s
            .orchestration
            .runs
            .iter()
            .rev()
            .find_map(|r| r.route_decision.as_ref().map(|d| d.candidates.as_slice()))
            .unwrap_or(&[]),
        PoolTier::Worker => s
            .orchestration
            .runs
            .iter()
            .rev()
            .find_map(|r| {
                if !r.worker_statuses.is_empty() {
                    Some(r.worker_statuses.as_slice())
                } else {
                    r.route_decision.as_ref().map(|d| d.candidates.as_slice())
                }
            })
            .unwrap_or(&[]),
    };

    for (idx, item) in entries.iter().enumerate() {
        let agent_name = s.agent_name(&item.agent);
        let item_model_key = item.model.as_ref().map(|m| {
            if m.provider_id.trim().is_empty() || m.model_id.contains('/') {
                m.model_id.trim().to_ascii_lowercase()
            } else {
                format!("{}/{}", m.provider_id.trim(), m.model_id.trim()).to_ascii_lowercase()
            }
        });
        let matched_cand = latest_candidates.iter().find(|c| {
            if !c.agent.eq_ignore_ascii_case(&item.agent) {
                return false;
            }
            let cand_model_key = c
                .model
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_ascii_lowercase);
            cand_model_key == item_model_key
        });
        let live_health = matched_cand.map(|c| c.health.as_str());
        let local_exhausted = item
            .machine
            .is_none()
            .then(|| agent_limits_exhausted(s, &item.agent, item.model.as_ref()))
            .flatten()
            .is_some();
        let remaining_pct: Option<u8> = if item.machine.is_none() {
            agent_min_remaining_pct(s, &item.agent, item.model.as_ref())
                .map(|p| p.round().clamp(0.0, 100.0) as u8)
                .or_else(|| matched_cand.and_then(|c| c.remaining_pct))
        } else {
            matched_cand.and_then(|c| c.remaining_pct)
        };
        let is_exhausted =
            local_exhausted || live_health == Some("exhausted") || remaining_pct == Some(0);
        let connected = s
            .agents
            .iter()
            .find(|a| a.id.eq_ignore_ascii_case(&item.agent))
            .is_some_and(|a| Standing::of(a) == Standing::Usable);
        let health_dot = if is_exhausted {
            k.c.warning.icon
        } else if live_health == Some("unavailable") {
            k.c.text_faint
        } else if live_health == Some("healthy") || connected || item.machine.is_some() {
            k.c.success.icon
        } else {
            k.c.text_faint
        };
        let model_info_name = item.model.as_ref().and_then(|m| {
            catalog_for_agent(s, &item.agent)
                .and_then(|view| catalog_model_info(view, m))
                .map(|i| i.name.as_str())
        });
        let model_label = item
            .model
            .as_ref()
            .map(|m| format_model_name(m, "Default", model_info_name))
            .unwrap_or_else(|| tr(language, "Agent default model"));
        let mut sub_label = item
            .model
            .as_ref()
            .filter(|m| !m.provider_id.is_empty())
            .map(|m| format!("{} · {model_label}", readable_catalog_id(&m.provider_id)))
            .unwrap_or(model_label);
        if let Some(v) = item.model.as_ref().and_then(|m| m.variant.as_deref()) {
            sub_label.push_str(" · ");
            sub_label.push_str(&readable_catalog_id(v));
        }
        if is_exhausted {
            sub_label.push_str(" · ");
            sub_label.push_str(tr_ref(language, "Quota limited"));
        }
        let has_remote_peers = allow_machine_cycle && s.peers.iter().any(|p| !p.current);
        // An entry without a machine runs on the computer whose settings
        // these are: another computer's are named after it.
        let machine_badge = item.machine.clone().unwrap_or_else(|| {
            let shown = shown_computer(s);
            if matches!(scope, PoolScope::Global) && shown != THIS_COMPUTER {
                s.computer_name(&shown)
            } else {
                tr(language, "This computer")
            }
        });

        let row_menu_kind = OpenMenu::MaoPoolRowModel { is_shepherd, idx };
        let row_picker_open = s.menu == Some(row_menu_kind);
        let item_agent_open = item.agent.clone();
        let pill_arrow = super::art::directional_arrow(
            s,
            k,
            10.0,
            if row_picker_open {
                -std::f32::consts::FRAC_PI_2
            } else {
                std::f32::consts::FRAC_PI_2
            },
            k.c.icon_muted,
        );
        let model_pill_ink = if is_exhausted {
            k.c.warning.fg
        } else if row_picker_open {
            k.c.text_accent
        } else {
            k.c.text_muted
        };
        let model_trigger = k
            .interactive(
                row()
                    .key(format!("{prefix}-model-btn-{idx}"))
                    .h(26.0)
                    .px(8.0)
                    .gap(5.0)
                    .center_y()
                    .radius(k.radius.md)
                    .fill(if row_picker_open {
                        k.c.bg_accent.alpha(0.12)
                    } else {
                        k.c.layer_02.alpha(0.55)
                    })
                    .focusable(true)
                    .role("button")
                    .expanded(row_picker_open)
                    .label(sub_label.clone())
                    .child(
                        text(sub_label)
                            .font(k.ty.small)
                            .color(model_pill_ink)
                            .single_line()
                            .truncate(),
                    )
                    .child(pill_arrow),
            )
            .on_press(move |s: &mut UiState| {
                if row_picker_open {
                    s.menu = None;
                } else {
                    open_shepherd_model_picker(
                        s,
                        OpenMenu::MaoPoolRowModel { is_shepherd, idx },
                        &item_agent_open,
                    );
                }
            });

        let disc_models = s
            .agents
            .iter()
            .find(|a| a.id == item.agent)
            .map(|a| a.models.as_slice())
            .unwrap_or(&[]);
        let catalog = catalog_for_agent(s, &item.agent).map(|arc| arc.as_ref());
        let row_picker_key = format!("{prefix}-row-picker-{idx}");
        let item_agent_m = item.agent.clone();
        let cur_model_clone = item.model.clone();
        let cur_model_clone2 = item.model.clone();
        let item_agent_m2 = item.agent.clone();

        let model_picker_el = super::model_picker::role_popup(
            s,
            k,
            layer,
            super::model_picker::RolePickerSpec {
                key: &row_picker_key,
                title: tr_ref(language, "Select model"),
                trigger: model_trigger,
                open: row_picker_open,
                preferred_side: rune::Side::Bottom,
                agent_id: &item.agent,
                agent_name: &agent_name,
                agents: &agent_choices,
                catalog,
                discovery_models: disc_models,
                current: item.model.as_ref(),
                allow_agent_default: true,
                agent_default_selected: item.model.is_none(),
                toggle_active_variant: true,
            },
            move |s, aid| {
                update_tier_pool_entry_agent(s, scope, tier, idx, aid);
                s.menu = Some(OpenMenu::MaoPoolRowModel { is_shepherd, idx });
            },
            move |s| update_tier_pool_entry_model(s, scope, tier, idx, None),
            move |s, provider_id, model_id| {
                let catalog = catalog_for_agent(s, &item_agent_m).map(|arc| arc.as_ref());
                let mut picked = composer::choose_model(
                    catalog,
                    cur_model_clone.as_ref(),
                    provider_id.clone(),
                    model_id.clone(),
                );
                if picked.variant.is_none() {
                    picked.variant =
                        default_tier_variant_for(s, tier, &item_agent_m, &provider_id, &model_id);
                }
                update_tier_pool_entry_model(s, scope, tier, idx, Some(picked));
            },
            move |s, provider_id, model_id, variant| {
                let catalog = catalog_for_agent(s, &item_agent_m2).map(|arc| arc.as_ref());
                let mut picked = composer::choose_model(
                    catalog,
                    cur_model_clone2.as_ref(),
                    provider_id,
                    model_id,
                );
                picked.variant = variant;
                update_tier_pool_entry_model(s, scope, tier, idx, Some(picked));
            },
        );

        let mut row_el = row()
            .key(format!("{prefix}-row-{idx}"))
            .w_full()
            .px(10.0)
            .py(6.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(
                Badge::new(format!("#{}", idx + 1))
                    .variant(BadgeVariant::Subtle)
                    .build(k),
            )
            .child(el().size(6.0, 6.0).radius(3.0).fill(health_dot))
            .child(agents::mark(&item.agent, 14.0, s.dark))
            .child(
                text(agent_name)
                    .font(k.ty.small_medium)
                    .color(k.c.text_base)
                    .single_line(),
            )
            .child(model_picker_el)
            .child(el().grow(1.0));
        if let Some(pct) = remaining_pct {
            if pct == 0 || is_exhausted || pct < 10 {
                let q_label = if pct == 0 || is_exhausted {
                    format!("{pct}%")
                } else {
                    format!("{pct}% · {}", tr_ref(language, "Low quota"))
                };
                let (q_fill, q_border, q_ink) = gate_status_colors(
                    k,
                    if pct == 0 || is_exhausted {
                        "failed"
                    } else {
                        "warning"
                    },
                );
                row_el = row_el.child(
                    row()
                        .h(20.0)
                        .px(6.5)
                        .center()
                        .radius(k.radius.sm)
                        .fill(q_fill)
                        .border(1.0, q_border)
                        .child(text(q_label).font(k.ty.caption()).color(q_ink)),
                );
            } else {
                row_el = row_el.child(
                    Badge::new(format!("{pct}%"))
                        .variant(BadgeVariant::Subtle)
                        .build(k),
                );
            }
        }
        if has_remote_peers {
            row_el = row_el.child(
                Button::new(machine_badge)
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .help(tr(language, "Computer"))
                    .on_press(move |s: &mut UiState| cycle_pool_entry_machine(s, scope, idx))
                    .build(k)
                    .key(format!("{prefix}-machine-{idx}")),
            );
        }
        pool_list = pool_list.child(
            row_el
                .child(
                    Button::new("↑")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .disabled(idx == 0)
                        .on_press(move |s: &mut UiState| {
                            move_tier_pool_entry(s, scope, tier, idx, -1)
                        })
                        .build(k)
                        .key(format!("{prefix}-up-{idx}")),
                )
                .child(
                    Button::new("↓")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .disabled(idx + 1 >= total)
                        .on_press(move |s: &mut UiState| {
                            move_tier_pool_entry(s, scope, tier, idx, 1)
                        })
                        .build(k)
                        .key(format!("{prefix}-down-{idx}")),
                )
                .child(
                    Button::new("×")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| {
                            remove_tier_pool_entry(s, scope, tier, idx)
                        })
                        .build(k)
                        .key(format!("{prefix}-rm-{idx}")),
                ),
        );
    }
    pool_list
}

/// Settings → Agents configuration card for Shepherd dual-tier orchestration,
/// Strong Shepherd Pool, Fast Bot Pool, live quota telemetry, and same-tier rotation.
pub fn settings_card(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let language = s.cfg.general.language;
    let beta_badge = Badge::new(tr_ref(language, "Beta"))
        .variant(BadgeVariant::Warning)
        .build(k);
    if !plugin_enabled(s) {
        return col()
            .key("settings-mao-card")
            .w_full()
            .gap(10.0)
            .px(18.0)
            .py(15.0)
            .radius(k.radius.lg)
            .fill(k.c.layer_01.alpha(0.65))
            .border(1.0, k.c.border_weak.alpha(0.55))
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .flex_wrap()
                    .child(icon(&glyphs::WORKFLOW, 16.0).color(k.c.icon_muted))
                    .child(
                        text(tr_ref(language, "Shepherd · Orchestration"))
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base),
                    )
                    .child(beta_badge)
                    .child(el().grow(1.0))
                    .child(
                        Button::new(tr_ref(language, "Enable Beta"))
                            .variant(ButtonVariant::Neutral)
                            .control_size(ControlSize::Small)
                            .on_press(|s: &mut UiState| {
                                s.edit(crate::config::ConfigEdit::PluginEnabled {
                                    plugin: "mao".into(),
                                    on: true,
                                });
                            })
                            .build(k)
                            .key("settings-mao-enable-beta"),
                    ),
            )
            .child(
                text(tr_ref(
                    language,
                    "Smart orchestration is currently in Beta and disabled by default. Enable it to orchestrate multi-agent planning, delegation, and independent review.",
                ))
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap()
                .w_full(),
            );
    }

    let enabled = s.cfg.ui.mao.enabled;
    // Another computer's settings not read yet are not shown: what is held
    // still belongs to the computer shown before. This computer's own show
    // what Desktop kept until they are read.
    let reading =
        shown_computer(s) != THIS_COMPUTER && settings_source(s) == SettingsSource::Reading;
    let add_shepherd_btn = tier_pool_add_menu(
        s,
        PoolScope::Global,
        k,
        layer,
        PoolTier::Shepherd,
        "+ Add Strong Model",
    );
    let add_worker_btn = tier_pool_add_menu(
        s,
        PoolScope::Global,
        k,
        layer,
        PoolTier::Worker,
        "+ Add Bot",
    );
    let shepherd_empty = s.cfg.ui.mao.shepherd_pool.is_empty();

    let shepherd_list = build_pool_tier_rows(s, PoolScope::Global,
        k,
        layer,
        PoolTier::Shepherd,
        "Click \"Recommended setup\" above or \"+ Add Strong Model\" to choose your lead models (e.g. Antigravity Carbon, Codex Astra, Claude Opus).",
        false,
    );
    let worker_list = build_pool_tier_rows(s, PoolScope::Global,
        k,
        layer,
        PoolTier::Worker,
        "Add fast or high-quota models (e.g. OpenCode Flash, Gemini Flash, Codex Luna, @mini) to run as Bots.",
        true,
    );

    let mut footer_options = row().w_full().gap(8.0).pt(4.0).center_y().flex_wrap();
    footer_options = footer_options
        .child(
            Button::new(tr_ref(language, "Disable Beta"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut UiState| {
                    s.edit(crate::config::ConfigEdit::PluginEnabled {
                        plugin: "mao".into(),
                        on: false,
                    });
                })
                .build(k)
                .key("settings-mao-disable-beta"),
        )
        .child(el().grow(1.0))
        .child(
            Button::new(format!("{} ↗", tr_ref(language, "Open Shepherd dashboard")))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut UiState| s.go(Mode::Mao))
                .build(k)
                .key("settings-mao-open"),
        );

    col()
        .key("settings-mao-card")
        .w_full()
        .gap(14.0)
        .px(18.0)
        .py(16.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01.alpha(0.65))
        .border(1.0, k.c.border_weak.alpha(0.55))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(icon(&glyphs::WORKFLOW, 16.0).color(k.c.text_accent))
                .child(
                    row()
                        .gap(6.0)
                        .center_y()
                        .grow(1.0)
                        .min_w(140.0)
                        .child(
                            text(tr_ref(language, "Shepherd · Orchestration"))
                                .font(k.ty.ui_medium)
                                .color(k.c.text_base)
                                .truncate(),
                        )
                        .child(beta_badge),
                )
                .child(if reading {
                    el()
                } else {
                    Button::new(tr_ref(language, "Recommended setup"))
                        .variant(if shepherd_empty {
                            ButtonVariant::Neutral
                        } else {
                            ButtonVariant::GhostMuted
                        })
                        .control_size(ControlSize::Small)
                        .on_press(apply_recommended_shepherd_pools)
                        .build(k)
                        .key("settings-mao-recommended")
                })
                .child(
                    Button::new(tr_ref(language, "Refresh quotas"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(|s: &mut UiState| s.refresh_account_limits(true))
                        .build(k)
                        .key("settings-mao-refresh-quotas"),
                )
                .child(
                    Button::new(if enabled {
                        tr_ref(language, "Shepherd enabled")
                    } else {
                        tr_ref(language, "Enable Shepherd")
                    })
                    .variant(if enabled {
                        ButtonVariant::Submit
                    } else {
                        ButtonVariant::Neutral
                    })
                    .control_size(ControlSize::Small)
                    .on_press(|s: &mut UiState| toggle_enabled(s, Slot::Start))
                    .build(k)
                    .key("settings-mao-toggle"),
                ),
        )
        .child(
            text(tr_ref(
                language,
                "Strong models in the Shepherd pool plan the work in your main session; fast models in the Bot pool build the pieces in grouped sub-sessions. The gateway checks the final changes and has a model that did not write them review them. When a model runs low on quota, the gateway hands its work to the next one in the pool.",
            ))
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap()
            .w_full(),
        )
        .child(source_note(s, k))
        .child(if reading {
            el()
        } else {
            col()
                .w_full()
                .gap(6.0)
                .pt(2.0)
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(
                                    text(tr_ref(
                                        language,
                                        "1. Shepherd pool · Plan & Review (strong models)",
                                    ))
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_base),
                                )
                                .child(
                                    text(tr_ref(
                                        language,
                                        "Plans the work, dispatches Bots, and checks each piece (#1 → #2 priority).",
                                    ))
                                    .font(k.ty.caption())
                                    .color(k.c.text_faint)
                                    .wrap(),
                                ),
                        )
                        .child(add_shepherd_btn),
                )
                .child(shepherd_list)
        })
        .child(if reading {
            el()
        } else {
            col()
                .w_full()
                .gap(6.0)
                .pt(2.0)
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(
                                    text(tr_ref(
                                        language,
                                        "2. Bot pool · Fast Coding & Fleet (fast / high-quota models)",
                                    ))
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_base),
                                )
                                .child(
                                    text(tr_ref(
                                        language,
                                        "Executes delegated sub-tasks, test runs, or @mini remote builds.",
                                    ))
                                    .font(k.ty.caption())
                                    .color(k.c.text_faint)
                                    .wrap(),
                                ),
                        )
                        .child(add_worker_btn),
                )
                .child(worker_list)
        })
        .child(if reading {
            el()
        } else {
            super::bots_view::section(s, k, layer)
        })
        .child(footer_options)
}

/// Which computer the settings shown belong to, when another computer is
/// shown: its own, still being read, or this computer's for a gateway that
/// keeps none. A computer never set up can take this computer's.
fn source_note(s: &UiState, k: &Kit) -> El {
    let shown = shown_computer(s);
    if shown == THIS_COMPUTER {
        return el();
    }
    let language = s.cfg.general.language;
    let name = s.computer_name(&shown);
    let line = |key: &str| tr(language, key).replace("{computer}", &name);
    let (message, offer) = match settings_source(s) {
        SettingsSource::Reading => (line("Reading the Shepherd settings of {computer}…"), false),
        SettingsSource::ThisComputer => (
            line(
                "The Gateway on {computer} cannot keep its own Shepherd settings, so orchestration started there uses this computer's. Update that Gateway to set them separately.",
            ),
            false,
        ),
        SettingsSource::Shown { rev: 0 } if this_computers_settings(s).is_some() => (
            line("Shepherd is not set up on {computer} yet."),
            true,
        ),
        SettingsSource::Shown { .. } => (
            line("These settings are saved on {computer} and apply to orchestration started there."),
            false,
        ),
    };
    let mut note = row()
        .key("settings-mao-source")
        .w_full()
        .gap(8.0)
        .px(10.0)
        .py(8.0)
        .center_y()
        .flex_wrap()
        .radius(k.radius.md)
        .fill(k.c.layer_02.alpha(0.6))
        .child(icon(&glyphs::COMPUTER, 14.0).color(k.c.icon_muted))
        .child(
            text(message)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap()
                .grow(1.0)
                .min_w(160.0),
        );
    if offer {
        note = note.child(
            Button::new(tr_ref(language, "Use this computer's settings"))
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(take_this_computers_settings)
                .build(k)
                .key("settings-mao-take-local"),
        );
    }
    note
}

pub(super) fn scoped_pool_rows(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let mut pools = col().w_full().gap(12.0);
    for (tier, title, add) in [
        (
            PoolTier::Shepherd,
            "Lead pool · Plan & Review",
            "+ Add Strong Model",
        ),
        (PoolTier::Worker, "Bot pool · Execution", "+ Add Bot"),
    ] {
        pools = pools
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .flex_wrap()
                    .child(text(tr_ref(s.cfg.general.language, title)).font(k.ty.small_medium))
                    .child(el().grow(1.0))
                    .child(tier_pool_add_menu(s, PoolScope::Run, k, layer, tier, add)),
            )
            .child(build_pool_tier_rows(
                s,
                PoolScope::Run,
                k,
                layer,
                tier,
                "No models configured",
                tier == PoolTier::Worker,
            ));
    }
    pools
}
