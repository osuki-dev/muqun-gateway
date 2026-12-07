//! Composer bar and the reviewer config menu.

use super::*;

// ---- Composer Bar -------------------------------------------------------------------------

pub fn composer_bar(s: &UiState, k: &Kit, layer: &mut Vec<El>, slot: Slot) -> El {
    let language = s.cfg.general.language;
    let enabled = is_slot_enabled(s, slot);
    let coder_id = active_coder_agent(s, slot);
    let asid = slot_asid(s, slot);
    let reviewer = effective_reviewer_for(s, &coder_id, asid);
    let max_rounds = effective_max_rounds(s, asid);

    let icon_color = if enabled {
        k.c.bg_accent
    } else {
        k.c.icon_muted
    };
    let text_accent = k.c.text_accent;
    let toggle = Button::new(tr_ref(language, "Shepherd"))
        .label_with(move |font, ink| {
            let tint = if enabled { text_accent } else { ink };
            row()
                .gap(5.0)
                .center_y()
                .child(icon(&glyphs::WORKFLOW, 13.0).color(icon_color))
                .child(text(tr_ref(language, "Shepherd")).font(font).color(tint))
        })
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help(tr(
            language,
            "Enable Coder ⇄ Reviewer intelligent orchestration",
        ))
        .on_press(move |s: &mut UiState| toggle_enabled(s, slot))
        .build(k)
        .key(match slot {
            Slot::Start => "mao-toggle-start",
            Slot::Session => "mao-toggle-session",
        })
        .h(28.0)
        .px(10.0)
        .py(0.0)
        .radius(k.radius.lg)
        .border(0.0, k.c.bg_accent.alpha(0.0));
    let toggle = if enabled {
        let [c0, c1, _] = crate::theme::look::highlight_colors_for(k, k.dark);
        toggle.linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [(0.0, c0.alpha(0.20)), (1.0, c1.alpha(0.14))],
        )
    } else {
        toggle.fill(k.c.layer_02.alpha(0.65))
    };

    let mut bar = row()
        .key(match slot {
            Slot::Start => "mao-bar-start",
            Slot::Session => "mao-bar-session",
        })
        .gap(6.0)
        .center_y()
        .flex_wrap()
        .child(toggle);

    let has_session_run = slot == Slot::Session
        && asid.is_some_and(|id| s.orchestration.run_for_session(id).is_some());
    if (enabled || has_session_run) && effective_auto_review(s, asid) {
        let anchor = match slot {
            Slot::Start => MaoMenuAnchor::StartComposer,
            Slot::Session => MaoMenuAnchor::SessionComposer,
        };
        let reviewer_menu = reviewer_config_menu(
            s,
            k,
            layer,
            anchor,
            &coder_id,
            &reviewer,
            max_rounds,
            Placement::TopStart,
        );
        bar = bar.child(reviewer_menu);
    }

    bar
}

fn reviewer_summary_label(
    s: &UiState,
    reviewer: &MaoRole,
    max_rounds: u8,
    language: Language,
) -> String {
    let agent_name = s.agent_name(&reviewer.agent);
    let (model, display) = resolved_reviewer_model(s, reviewer);
    let machine_suffix = reviewer.machine.as_deref().map(|m| {
        let label = s
            .peers
            .iter()
            .find(|p| p.server_id == m || p.name == m)
            .map(|p| p.name.as_str())
            .unwrap_or(m);
        format!(" @ {label}")
    });
    let mut parts = vec![format!(
        "{}: {agent_name}{}",
        tr_ref(language, "Reviewer"),
        machine_suffix.as_deref().unwrap_or("")
    )];
    if let Some(m) = &model {
        parts.push(format_model_name(m, "Default", display));
        if let Some(v) = m.variant.as_deref() {
            parts.push(readable_catalog_id(v));
        }
    }
    parts.push(format!("{max_rounds}R"));
    parts.join(" · ")
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reviewer_config_menu(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    anchor: MaoMenuAnchor,
    coder_id: &str,
    reviewer: &MaoRole,
    max_rounds: u8,
    placement: Placement,
) -> El {
    let slot = anchor.slot();
    let language = s.cfg.general.language;
    let open = s.menu == Some(OpenMenu::MaoReviewer(anchor));
    let model_picker_open = s.menu == Some(OpenMenu::MaoReviewerModel(anchor));
    let section = s.orchestration.menu_section.unwrap_or(MenuSection::Rounds);
    let summary = reviewer_summary_label(s, reviewer, max_rounds, language);
    let rev_agent_id = reviewer.agent.clone();
    let dark = s.dark;
    let arrow = super::art::directional_arrow(
        s,
        k,
        11.0,
        if open || model_picker_open {
            -std::f32::consts::FRAC_PI_2
        } else {
            std::f32::consts::FRAC_PI_2
        },
        k.c.icon_muted,
    );

    let trigger = Button::new(summary.clone())
        .label_with(move |font, ink| {
            row()
                .gap(6.0)
                .center_y()
                .child(agents::mark(&rev_agent_id, 13.0, dark))
                .child(text(summary).font(font).color(ink).truncate())
                .child(arrow)
        })
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .expanded(open || model_picker_open)
        .on_press(move |s: &mut UiState| {
            if open || model_picker_open {
                s.menu = None;
            } else {
                let coder = active_coder_agent(s, slot);
                let asid = slot_asid(s, slot).map(str::to_string);
                let role = effective_reviewer_for(s, &coder, asid.as_deref());
                ensure_reviewer_catalog(s, &role.agent);
                s.orchestration.menu_section = Some(MenuSection::Rounds);
                s.menu = Some(OpenMenu::MaoReviewer(anchor));
            }
        })
        .build(k)
        .key(anchor.pill_key())
        .h(28.0)
        .px(10.0)
        .py(0.0)
        .radius(k.radius.lg)
        .border(0.0, k.c.bg_accent.alpha(0.0));
    let trigger = if open || model_picker_open {
        let [c0, c1, _] = crate::theme::look::highlight_colors_for(k, k.dark);
        trigger.linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [(0.0, c0.alpha(0.20)), (1.0, c1.alpha(0.14))],
        )
    } else {
        trigger.fill(k.c.layer_02.alpha(0.65))
    };

    let (resolved_model, model_display) = resolved_reviewer_model(s, reviewer);
    if model_picker_open {
        let agent_choices: Vec<(String, String)> = usable_agents(s)
            .into_iter()
            .map(|a| {
                let name = s.agent_name(&a.id);
                (a.id, name)
            })
            .collect();
        let rev_agent_name = s.agent_name(&reviewer.agent);
        let disc_models = s
            .agents
            .iter()
            .find(|a| a.id == reviewer.agent)
            .map(|a| a.models.as_slice())
            .unwrap_or(&[]);
        let catalog = catalog_for_agent(s, &reviewer.agent).map(|arc| arc.as_ref());
        let preferred_side = match placement {
            Placement::TopStart | Placement::TopEnd => rune::Side::Top,
            _ => rune::Side::Bottom,
        };
        let picker_key = format!("{}-model-picker", anchor.menu_key());
        return super::model_picker::role_popup(
            s,
            k,
            layer,
            super::model_picker::RolePickerSpec {
                key: &picker_key,
                title: tr_ref(language, "Select model"),
                trigger,
                open: true,
                preferred_side,
                agent_id: &reviewer.agent,
                agent_name: &rev_agent_name,
                agents: &agent_choices,
                catalog,
                discovery_models: disc_models,
                current: resolved_model.as_ref(),
                allow_agent_default: true,
                agent_default_selected: reviewer.model.is_none() && resolved_model.is_none(),
                toggle_active_variant: true,
            },
            move |s, aid| {
                set_reviewer_agent(s, anchor, aid);
                s.menu = Some(OpenMenu::MaoReviewerModel(anchor));
            },
            move |s| set_reviewer_default_model(s, anchor),
            move |s, p, m| set_reviewer_model_with_variant(s, anchor, p, m, None),
            move |s, p, m, v| set_reviewer_model_with_variant(s, anchor, p, m, Some(v)),
        );
    }

    let mut menu = Menu::new(anchor.menu_key())
        .placement(placement)
        .trigger(trigger)
        .open(open)
        .min_width(280.0)
        .on_close(|s: &mut UiState| s.menu = None);

    let coder_name = s.agent_name(coder_id);
    let rev_name = s.agent_name(&reviewer.agent);
    let current_asid = slot_asid(s, slot);
    let is_session_custom = has_session_config_override(s, current_asid);
    let scope_note = match slot {
        Slot::Session if is_session_custom => tr_ref(language, "Session custom"),
        Slot::Session => tr_ref(language, "Global default"),
        Slot::Start => tr_ref(language, "Global default"),
    };
    menu = menu.group_label(format!("{coder_name} ⇄ {rev_name} · {scope_note}"));

    let current_model_name = resolved_model
        .as_ref()
        .map(|m| {
            let base = format_model_name(m, "Default", model_display);
            match m.variant.as_deref().map(readable_catalog_id) {
                Some(eff) => format!("{rev_name} · {base} · {eff}"),
                None => format!("{rev_name} · {base}"),
            }
        })
        .unwrap_or_else(|| format!("{rev_name} · {}", tr_ref(language, "Default")));
    menu = menu.item(
        MenuItem::new(tr_ref(language, "Select model"))
            .badge(current_model_name)
            .on_select(move |s: &mut UiState| {
                let coder = active_coder_agent(s, slot);
                let asid = slot_asid(s, slot).map(str::to_string);
                let role = effective_reviewer_for(s, &coder, asid.as_deref());
                open_shepherd_model_picker(s, OpenMenu::MaoReviewerModel(anchor), &role.agent);
            }),
    );

    // 4. Reviewer target computer (when fleet peers are linked)
    if s.peers.len() > 1 {
        let current_machine_label = reviewer
            .machine
            .as_deref()
            .map(|m| {
                s.peers
                    .iter()
                    .find(|p| p.server_id == m || p.name == m)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| m.to_string())
            })
            .unwrap_or_else(|| tr(language, "This computer"));
        let mut machine_entries = vec![MenuEntry::item(
            MenuItem::new(tr_ref(language, "This computer"))
                .checked(reviewer.machine.is_none())
                .on_select(move |s: &mut UiState| set_reviewer_machine(s, anchor, None)),
        )];
        for peer in &s.peers {
            if peer.current {
                continue;
            }
            let target_id = peer.name.clone();
            let is_on = reviewer
                .machine
                .as_deref()
                .is_some_and(|m| m == peer.name || m == peer.server_id);
            let badge = if peer.reachable {
                tr_ref(language, "Online")
            } else {
                tr_ref(language, "Offline")
            };
            machine_entries.push(MenuEntry::item(
                MenuItem::new(peer.name.clone())
                    .badge(badge)
                    .checked(is_on)
                    .disabled(!peer.reachable)
                    .on_select(move |s: &mut UiState| {
                        set_reviewer_machine(s, anchor, Some(target_id.clone()));
                    }),
            ));
        }
        menu = menu.item(
            MenuItem::new(tr_ref(language, "Computer"))
                .badge(current_machine_label)
                .submenu(machine_entries, section == MenuSection::Machine)
                .on_select(move |s: &mut UiState| {
                    s.orchestration.menu_section = Some(MenuSection::Machine);
                    s.menu = Some(OpenMenu::MaoReviewer(anchor));
                }),
        );
    }

    // 5. Max review rounds
    let round_entries: Vec<MenuEntry> = [1_u8, 2, 3, 5]
        .into_iter()
        .map(|n| {
            MenuEntry::item(
                MenuItem::new(format!("{n}"))
                    .description(tr(language, "Max Coder ⇄ Reviewer rounds"))
                    .checked(max_rounds == n)
                    .on_select(move |s: &mut UiState| set_max_rounds(s, anchor, n)),
            )
        })
        .collect();
    menu = menu.item(
        MenuItem::new(tr_ref(language, "Max review rounds"))
            .badge(format!("{max_rounds}"))
            .submenu(round_entries, section == MenuSection::Rounds)
            .on_select(move |s: &mut UiState| {
                s.orchestration.menu_section = Some(MenuSection::Rounds);
                s.menu = Some(OpenMenu::MaoReviewer(anchor));
            }),
    );

    let effective_failover = effective_auto_failover(s, current_asid);
    let effective_review = effective_auto_review(s, current_asid);
    menu = menu.separator();
    menu = menu
        .item(
            MenuItem::new(tr_ref(language, "Auto code review"))
                .checked(effective_review)
                .on_select(move |s: &mut UiState| toggle_auto_review(s, anchor)),
        )
        .item(
            MenuItem::new(tr_ref(language, "Auto-failover on quota limit"))
                .checked(effective_failover)
                .on_select(move |s: &mut UiState| toggle_auto_failover(s, anchor)),
        )
        .item(
            MenuItem::new(tr_ref(language, "Agent & model pool"))
                .badge(if s.cfg.ui.mao.agent_pool.is_empty() {
                    tr(language, "Not configured")
                } else {
                    format!("{}", s.cfg.ui.mao.agent_pool.len())
                })
                .on_select(|s: &mut UiState| {
                    s.menu = None;
                    s.settings_tab = super::SettingsTab::Agents;
                    s.go(Mode::Settings);
                }),
        );
    if slot == Slot::Session && is_session_custom {
        menu = menu.item(
            MenuItem::new(tr_ref(language, "Reset to global default"))
                .on_select(move |s: &mut UiState| reset_session_mao_config(s, anchor)),
        );
    }
    menu = menu.separator().item(
        MenuItem::new(tr_ref(language, "Open Shepherd dashboard"))
            .icon(&glyphs::WORKFLOW)
            .badge(if s.orchestration.runs.is_empty() {
                String::new()
            } else {
                s.orchestration.runs.len().to_string()
            })
            .on_select(|s: &mut UiState| {
                s.menu = None;
                s.go(Mode::Mao);
            }),
    );

    menu.build(k, layer)
}
