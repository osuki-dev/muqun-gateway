//! Run detail: headline, pipeline rail and run inspector.

use super::*;

pub(super) fn detail_headline(
    run: &MaoRun,
    lead_name: &str,
    reviewer_name: &str,
    code_task: bool,
    language: Language,
) -> String {
    let phase = match shown(run, language) {
        Shown::Phase(phase) => phase,
        Shown::Text(text) => return text,
    };
    let high = run.findings.iter().filter(|f| f.severity == "high").count();
    let total = run.findings.len();
    match &phase {
        MaoPhase::Coding { round } if *round == 1 => format!(
            "{lead_name} {}",
            tr_ref(language, "is working on your goal.")
        ),
        MaoPhase::Coding { round } => format!(
            "{lead_name} {} (#{round}/{})",
            tr_ref(language, "is applying review feedback"),
            run.max_rounds
        ),
        MaoPhase::Reviewing { round } => format!(
            "{reviewer_name} {} ({round}/{})",
            if code_task {
                tr_ref(language, "is reviewing workspace changes")
            } else {
                tr_ref(language, "is reviewing the deliverable")
            },
            run.max_rounds
        ),
        MaoPhase::Approved { .. } => {
            if run.skip_review && !code_task {
                format!(
                    "{lead_name} {}",
                    tr_ref(language, "finished directly on the fast path.")
                )
            } else {
                format!("{} {lead_name}", tr_ref(language, "Completed by"))
            }
        }
        MaoPhase::ChangesRequested { .. } => {
            if high > 0 {
                format!(
                    "{high} {} · {} {total}",
                    tr_ref(language, "high-priority issues need your decision"),
                    tr_ref(language, "Total")
                )
            } else if total > 0 {
                format!(
                    "{total} {}",
                    tr_ref(language, "review items need your decision")
                )
            } else {
                tr(
                    language,
                    "Reviewer suggested improvements before finishing.",
                )
            }
        }
        MaoPhase::Failed { error } => {
            if is_reviewer_failure(run, error) && total > 0 {
                format!(
                    "{} · {total} {}",
                    tr_ref(language, "Review interrupted"),
                    tr_ref(language, "earlier findings preserved")
                )
            } else if is_reviewer_failure(run, error) {
                tr(language, "Review interrupted before completion")
            } else {
                tr(language, "Execution paused due to an error")
            }
        }
        MaoPhase::Cancelled => tr(language, "Collaboration stopped."),
    }
}

/// Vertical orchestration pipeline rail: Lead -> (optional parallel Subtasks) -> Reviewer.
/// Replaces rigid 3-pill steppers and oversized empty half-width agent boxes.
fn pipeline_rail(
    s: &UiState,
    k: &Kit,
    run: &MaoRun,
    coder_live: &AgentLiveSnapshot,
    rev_live: &AgentLiveSnapshot,
    language: Language,
) -> El {
    let lead_name = s.agent_name(&run.coder.agent);
    let lead_model = role_model_short(s, &run.coder);
    let rev_name = s.agent_name(&run.reviewer.agent);
    let rev_model = role_model_short(s, &run.reviewer);
    let reviewer_failed =
        matches!(&run.phase, MaoPhase::Failed { error } if is_reviewer_failure(run, error));

    let lead_dot = match &run.phase {
        MaoPhase::Coding { .. } => k.c.text_accent,
        MaoPhase::Failed { .. } if !reviewer_failed => k.c.danger.icon,
        MaoPhase::Cancelled => k.c.text_faint,
        _ => k.c.success.icon,
    };
    let lead_open_asid = (!run.coder_asid.is_empty()
        && !run.coder_asid.starts_with("new-")
        && s.selected.as_deref() != Some(run.coder_asid.as_str()))
    .then(|| run.coder_asid.clone());
    let lead_title = match lead_model {
        Some(m) => format!("{} · {lead_name} · {m}", tr_ref(language, "Shepherd")),
        None => format!("{} · {lead_name}", tr_ref(language, "Shepherd")),
    };
    let lead_computer =
        (!run.computer.trim().is_empty()).then(|| s.computer_short_name(&run.computer));
    let lead_subtitle = if coder_live.status_label == coder_live.activity_line
        || coder_live.activity_line.is_empty()
    {
        coder_live.status_label.clone()
    } else {
        format!("{} · {}", coder_live.status_label, coder_live.activity_line)
    };

    let mut lead_row = row()
        .key("mao-rail-lead")
        .w_full()
        .px(12.0)
        .py(9.0)
        .gap(10.0)
        .center_y()
        .radius(k.radius.lg)
        .fill(k.c.layer_01.alpha(0.55))
        .child(el().size(8.0, 8.0).radius(4.0).fill(lead_dot))
        .child(agents::mark(&run.coder.agent, 14.0, s.dark))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(
                            text(lead_title)
                                .font(k.ty.small_medium)
                                .color(k.c.text_base)
                                .single_line()
                                .truncate(),
                        )
                        .children(lead_computer.map(|comp| {
                            el().px(5.0)
                                .py(1.0)
                                .radius(k.radius.sm)
                                .fill(k.c.text_base.alpha(0.07))
                                .child(
                                    text(comp)
                                        .font(k.ty.caption())
                                        .color(k.c.text_faint)
                                        .single_line(),
                                )
                        })),
                )
                .child(
                    text(lead_subtitle)
                        .font(k.ty.caption())
                        .color(k.c.text_muted)
                        .single_line()
                        .truncate(),
                ),
        );
    if let Some(asid) = lead_open_asid {
        lead_row = lead_row.child(
            Button::new(tr_ref(language, "Open"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| s.open_session(&asid))
                .build(k)
                .key("mao-rail-lead-open"),
        );
    }

    let mut rail = col()
        .key("mao-pipeline-rail")
        .w_full()
        .gap(6.0)
        .child(
            text(tr_ref(language, "Participants"))
                .font(k.ty.caption())
                .color(k.c.text_faint),
        )
        .child(lead_row);

    // Parallel / delegated subtasks indented under Lead when present.
    if !run.subtasks.is_empty() {
        let mut sub_col = col().key("mao-rail-subtasks").w_full().pl(18.0).gap(4.0);
        let coder_parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
            .then_some(run.coder_asid.as_str());
        for (idx, sub) in run.subtasks.iter().enumerate() {
            let sub_dot = match sub.state.as_str() {
                "working" | "dispatching" => k.c.text_accent,
                "done" | "idle_unconfirmed" => k.c.success.icon,
                "waiting" => k.c.warning.icon,
                "failed" => k.c.danger.icon,
                _ => k.c.text_faint,
            };
            let agent_id = sub.agent().unwrap_or_default();
            let sub_detail = sub
                .progress
                .as_deref()
                .or(sub.summary.as_deref())
                .map(clean_one_line)
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| sub.state.clone());
            let mut sub_row = row()
                .key(format!("mao-rail-sub-{idx}"))
                .w_full()
                .px(10.0)
                .py(7.0)
                .gap(8.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_01.alpha(0.42))
                .child(el().size(6.0, 6.0).radius(3.0).fill(sub_dot))
                .child(agents::mark(agent_id, 12.0, s.dark))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            row()
                                .w_full()
                                .gap(6.0)
                                .center_y()
                                .children(sub.machine.as_deref().filter(|m| !m.is_empty()).map(
                                    |m| {
                                        el().px(5.0)
                                            .py(1.0)
                                            .radius(k.radius.sm)
                                            .fill(k.c.text_base.alpha(0.07))
                                            .child(
                                                text(s.computer_short_name(m))
                                                    .font(k.ty.caption())
                                                    .color(k.c.text_faint)
                                                    .single_line(),
                                            )
                                    },
                                ))
                                .child(
                                    text(match sub.agent() {
                                        Some(agent) => format!(
                                            "{} · {} · {}",
                                            tr_ref(language, "Bot"),
                                            s.agent_name(agent),
                                            sub.title
                                        ),
                                        None => {
                                            format!("{} · {}", tr_ref(language, "Bot"), sub.title)
                                        }
                                    })
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_base)
                                    .single_line()
                                    .truncate()
                                    .grow(1.0)
                                    .min_w(0.0),
                                ),
                        )
                        .child(
                            text(sub_detail)
                                .font(k.ty.caption())
                                .color(k.c.text_muted)
                                .single_line()
                                .truncate(),
                        ),
                );
            if let Some(ref sub_asid) = sub.asid {
                if !sub_asid.is_empty() && !sub_asid.starts_with("new-") {
                    let target = sub_asid.clone();
                    let parent = coder_parent.map(str::to_string);
                    let agent_owned = sub.agent().map(str::to_string);
                    sub_row = sub_row.child(
                        Button::new(tr_ref(language, "Open"))
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut UiState| {
                                s.remember_subagent_context_with_agent(
                                    &target,
                                    parent.as_deref(),
                                    agent_owned.as_deref(),
                                );
                                if let Some(ref p) = parent {
                                    s.open_detail(p, &target);
                                } else {
                                    s.open_session(&target);
                                }
                            })
                            .build(k)
                            .key(format!("mao-rail-sub-open-{idx}")),
                    );
                }
            }
            sub_col = sub_col.child(sub_row);
        }
        rail = rail.child(sub_col);
    }

    // Reviewer node: ONLY shown when an external Reviewer actually runs or `auto_review` is enabled.
    if run.has_external_review() {
        let reviewer_started = run.reviewer_asid.is_some()
            || matches!(
                run.phase,
                MaoPhase::Reviewing { .. }
                    | MaoPhase::ChangesRequested { .. }
                    | MaoPhase::Approved { .. }
            )
            || reviewer_failed;
        let rev_title = match rev_model {
            Some(m) => format!("{} · {rev_name} · {m}", tr_ref(language, "Reviewer")),
            None => format!("{} · {rev_name}", tr_ref(language, "Reviewer")),
        };
        if !reviewer_started {
            rail = rail.child(
                row()
                    .key("mao-rail-reviewer-next")
                    .w_full()
                    .px(12.0)
                    .py(7.0)
                    .gap(8.0)
                    .center_y()
                    .radius(k.radius.lg)
                    .fill(k.c.layer_01.alpha(0.30))
                    .child(el().size(7.0, 7.0).radius(3.5).border(1.0, k.c.text_faint))
                    .child(agents::mark(&run.reviewer.agent, 12.0, s.dark))
                    .child(
                        text(if run.skip_review {
                            format!(
                                "{rev_title} · {}",
                                tr_ref(language, "Skipped for lightweight query")
                            )
                        } else {
                            format!(
                                "{rev_title} · {} {}R",
                                tr_ref(language, "Next · max"),
                                run.max_rounds
                            )
                        })
                        .font(k.ty.caption())
                        .color(k.c.text_faint)
                        .single_line()
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                    ),
            );
        } else if !(run.skip_review && run.reviewer_asid.is_none() && run.files.is_empty()) {
            let rev_dot = match &run.phase {
                MaoPhase::Reviewing { .. } => k.c.text_accent,
                MaoPhase::Approved { .. } => k.c.success.icon,
                MaoPhase::ChangesRequested { .. } => k.c.warning.icon,
                MaoPhase::Failed { .. } if reviewer_failed => k.c.danger.icon,
                _ => k.c.text_faint,
            };
            let rev_subtitle = if matches!(run.phase, MaoPhase::Reviewing { .. }) {
                format!("{} · {}", rev_live.status_label, rev_live.activity_line)
            } else {
                // What the reviewer said, never a verdict of its own: an
                // approved run's line is the Lead's.
                let said = match &run.phase {
                    MaoPhase::Approved { .. } => run.clean_review_summary().to_string(),
                    phase => phase_summary_line(run, phase, &lead_name, &rev_name, language),
                };
                if run.findings.is_empty() {
                    said
                } else {
                    format!(
                        "{} {} · {said}",
                        run.findings.len(),
                        tr_ref(language, "issues")
                    )
                }
            };
            let mut rev_row = row()
                .key("mao-rail-reviewer")
                .w_full()
                .px(12.0)
                .py(9.0)
                .gap(10.0)
                .center_y()
                .radius(k.radius.lg)
                .fill(k.c.layer_01.alpha(0.55))
                .child(el().size(8.0, 8.0).radius(4.0).fill(rev_dot))
                .child(agents::mark(&run.reviewer.agent, 14.0, s.dark))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(rev_title)
                                .font(k.ty.small_medium)
                                .color(k.c.text_base)
                                .single_line()
                                .truncate(),
                        )
                        .child(
                            text(clean_one_line(&rev_subtitle))
                                .font(k.ty.caption())
                                .color(k.c.text_muted)
                                .single_line()
                                .truncate(),
                        ),
                );
            if let Some(ref rev_asid) = run.reviewer_asid {
                if !rev_asid.is_empty() && !rev_asid.starts_with("new-") {
                    let target = rev_asid.clone();
                    let parent = (!run.coder_asid.is_empty()
                        && !run.coder_asid.starts_with("new-")
                        && run.coder_asid != target)
                        .then(|| run.coder_asid.clone());
                    let rev_agent = run.reviewer.agent.clone();
                    rev_row = rev_row.child(
                        Button::new(tr_ref(language, "Open"))
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut UiState| {
                                s.remember_subagent_context_with_agent(
                                    &target,
                                    parent.as_deref(),
                                    (!rev_agent.is_empty()).then_some(rev_agent.as_str()),
                                );
                                if let Some(ref p) = parent {
                                    s.open_detail(p, &target);
                                } else {
                                    s.open_session(&target);
                                }
                            })
                            .build(k)
                            .key("mao-rail-rev-open"),
                    );
                }
            }
            rail = rail.child(rev_row);
        }
    }

    rail
}

pub(super) fn page_detail(s: &UiState, k: &Kit, run: &MaoRun) -> El {
    let body = run_inspector(s, k, run, false);
    col()
        .key(format!("mao-detail-{}", run.id))
        .w(0.0)
        .grow(0.65)
        .min_w(0.0)
        .h_full()
        .min_h(0.0)
        .child(
            col()
                .key("mao-detail-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(body)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_bar(k),
        )
}

pub(super) fn run_inspector(s: &UiState, k: &Kit, run: &MaoRun, compact: bool) -> El {
    let language = s.cfg.general.language;
    let now = now_ms();
    let code_task = is_code_task(run);
    let lead_name = s.agent_name(&run.coder.agent);
    let reviewer_name = s.agent_name(&run.reviewer.agent);
    let session_title = session_display_title(s, run);
    let coder_live = inspect_agent_live(
        s,
        k,
        Some(run.coder_asid.as_str()),
        matches!(run.phase, MaoPhase::Coding { .. }),
        language,
    );
    let rev_live = inspect_agent_live(
        s,
        k,
        run.reviewer_asid.as_deref(),
        matches!(run.phase, MaoPhase::Reviewing { .. }),
        language,
    );
    let offered = actions::offered(s, run, actions::Place::Detail);
    // Findings are picked for a rework.
    let actionable = offered.contains(&actions::Act::Rework);
    // The note goes with the next round, or with the resume.
    let note_for = offered
        .iter()
        .find(|act| matches!(act, actions::Act::Rework | actions::Act::Resume))
        .cloned();
    let diff_target = (!run.coder_asid.starts_with("new-")).then(|| run.coder_asid.clone());

    // Compact turn navigator (replaces cluttered multi-row grey turn pills).
    let session_turns = s.orchestration.turns_for_group(run.session_group_key());
    let group_key = run.session_group_key().to_string();
    let turns_open = s.orchestration.expanded_turns.contains(&group_key);
    let turn_pos = session_turns
        .iter()
        .position(|t| t.id == run.id)
        .unwrap_or(0);
    let turn_nav = (session_turns.len() > 1).then(|| {
        let total = session_turns.len();
        let display_num = total.saturating_sub(turn_pos);
        let prev_id = session_turns.get(turn_pos + 1).map(|t| t.id.clone());
        let next_id = turn_pos
            .checked_sub(1)
            .and_then(|i| session_turns.get(i))
            .map(|t| t.id.clone());
        let gk = group_key.clone();
        row()
            .key("mao-turn-nav")
            .gap(4.0)
            .center_y()
            .child(
                crate::ui::art::direction_button(
                    s,
                    k,
                    tr_ref(language, "Previous"),
                    std::f32::consts::PI,
                )
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .disabled(prev_id.is_none())
                .on_press(move |s: &mut UiState| {
                    if let Some(id) = prev_id.clone() {
                        s.orchestration.selected_run = Some(id);
                        s.orchestration.finding_severity_filter = None;
                    }
                })
                .build(k)
                .key("mao-turn-prev"),
            )
            .child({
                let turn_label = format!("{} {display_num}/{total}", tr_ref(language, "Turn"));
                let turn_arrow = crate::ui::art::directional_arrow(
                    s,
                    k,
                    11.5,
                    if turns_open {
                        -std::f32::consts::FRAC_PI_2
                    } else {
                        std::f32::consts::FRAC_PI_2
                    },
                    k.c.icon_muted,
                )
                .a11y_hidden();
                Button::new(turn_label.clone())
                    .label_with(move |font, ink| {
                        row()
                            .gap(5.0)
                            .center_y()
                            .child(text(turn_label).font(font).color(ink))
                            .child(turn_arrow)
                    })
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| toggle_turns_expanded(s, &gk))
                    .build(k)
                    .key("mao-turn-toggle")
            })
            .child(
                crate::ui::art::direction_button(s, k, tr_ref(language, "Next"), 0.0)
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .disabled(next_id.is_none())
                    .on_press(move |s: &mut UiState| {
                        if let Some(id) = next_id.clone() {
                            s.orchestration.selected_run = Some(id);
                            s.orchestration.finding_severity_filter = None;
                        }
                    })
                    .build(k)
                    .key("mao-turn-next"),
            )
    });

    let turn_drawer = (session_turns.len() > 1 && turns_open).then(|| {
        let total = session_turns.len();
        let mut drawer = col()
            .key("mao-turn-drawer")
            .w_full()
            .padding(8.0)
            .gap(4.0)
            .radius(k.radius.lg)
            .fill(k.c.layer_01.alpha(0.65));
        for (idx, item) in session_turns.iter().take(10).enumerate() {
            let active = item.id == run.id;
            let id = item.id.clone();
            let gk = group_key.clone();
            let num = total.saturating_sub(idx);
            drawer = drawer.child(
                row()
                    .key(format!("mao-turn-pick-{idx}-{}", item.id))
                    .w_full()
                    .px(8.0)
                    .py(6.0)
                    .gap(8.0)
                    .center_y()
                    .radius(k.radius.md)
                    .fill(if active {
                        k.c.bg_accent.alpha(0.14)
                    } else {
                        k.c.layer_02.alpha(0.45)
                    })
                    .on_press(move |s: &mut UiState| {
                        s.orchestration.selected_run = Some(id.clone());
                        s.orchestration.finding_severity_filter = None;
                        s.orchestration.expanded_turns.remove(&gk);
                    })
                    .child(
                        text(format!("#{num}"))
                            .font(k.ty.small_medium)
                            .color(if active {
                                k.c.text_accent
                            } else {
                                k.c.text_faint
                            })
                            .single_line(),
                    )
                    .child(
                        text(concise_excerpt(&item.goal, 76))
                            .font(k.ty.small)
                            .color(k.c.text_base)
                            .single_line()
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .child(phase_badge_for_run(k, item, language))
                    .child(
                        text(ago(item.updated_ms, now, language))
                            .font(k.ty.small)
                            .color(k.c.text_faint)
                            .single_line(),
                    ),
            );
        }
        drawer
    });

    // Top detail header: session title + turn nav + optional Overview jump in compact Dock window.
    let detail_header = col()
        .key("mao-detail-header")
        .w_full()
        .gap(8.0)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(
                    text(session_title)
                        .font(TextStyle {
                            size: if compact { 15.0 } else { 18.0 },
                            line_height: if compact { 20.0 } else { 24.0 },
                            ..k.ty.ui_medium
                        })
                        .color(k.c.text_base)
                        .truncate()
                        .grow(1.0)
                        .min_w(120.0),
                )
                .children(turn_nav)
                .children(compact.then(|| {
                    Button::new(format!("{} ↗", tr_ref(language, "Overview")))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(|s: &mut UiState| {
                            s.switch_plugin_surface("mao", crate::plugin::PluginSlot::Page)
                        })
                        .build(k)
                        .key("mao-win-full")
                })),
        )
        .children(turn_drawer);

    // Layer 1: Clean borderless Status & Decision Hero Card (goal shown ONCE here).
    let (hero_wash, hero_ink) = match &run.phase {
        MaoPhase::Approved { .. } => (
            k.c.layer_01.mix(k.c.success.icon, 0.08).alpha(0.75),
            k.c.success.fg,
        ),
        MaoPhase::Coding { .. } | MaoPhase::Reviewing { .. } => (
            k.c.layer_01.mix(k.c.bg_accent, 0.08).alpha(0.75),
            k.c.text_base,
        ),
        MaoPhase::ChangesRequested { .. } => (
            k.c.layer_01.mix(k.c.warning.icon, 0.10).alpha(0.80),
            k.c.warning.fg,
        ),
        MaoPhase::Failed { .. } => (
            k.c.layer_01.mix(k.c.danger.icon, 0.09).alpha(0.80),
            k.c.danger.fg,
        ),
        MaoPhase::Cancelled => (k.c.layer_01.alpha(0.55), k.c.text_muted),
    };
    let excluded = s.orchestration.excluded_findings.get(&run.id);

    let visible_files = run.workspace_files();
    let mut hero_actions = row().w_full().gap(6.0).center_y().flex_wrap();
    let mut has_hero_actions = false;
    if run.is_active() {
        let active_target =
            if matches!(run.phase, MaoPhase::Reviewing { .. }) || rev_live.waiting_attention {
                run.reviewer_asid
                    .clone()
                    .filter(|id| !id.is_empty() && !id.starts_with("new-"))
                    .or_else(|| diff_target.clone())
            } else {
                diff_target.clone()
            };
        if let Some(target) = active_target {
            if s.selected.as_deref() != Some(target.as_str())
                || coder_live.waiting_attention
                || rev_live.waiting_attention
            {
                has_hero_actions = true;
                hero_actions = hero_actions.child(
                    Button::new(
                        if coder_live.waiting_attention || rev_live.waiting_attention {
                            tr_ref(language, "Review action")
                        } else {
                            tr_ref(language, "Open live session")
                        },
                    )
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| s.open_session(&target))
                    .build(k)
                    .key("mao-detail-open-live"),
                );
            }
        }
    }
    let run_buttons = actions::buttons(s, k, run, actions::Place::Detail);
    has_hero_actions |= !run_buttons.is_empty();
    hero_actions = hero_actions.children(run_buttons);

    if code_task && !visible_files.is_empty() {
        if let Some(ref target) = diff_target {
            has_hero_actions = true;
            let t = target.clone();
            hero_actions = hero_actions.child(
                Button::new(format!(
                    "{} ({})",
                    tr_ref(language, "View diff"),
                    visible_files.len()
                ))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| open_run_diff(s, &t))
                .build(k)
                .key("mao-detail-diff"),
            );
        }
    }
    if !run.is_active() {
        if let Some(ref target) = diff_target {
            if s.selected.as_deref() != Some(target.as_str()) {
                has_hero_actions = true;
                let t = target.clone();
                hero_actions = hero_actions.child(
                    Button::new(tr_ref(language, "Enter session"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| s.open_session(&t))
                        .build(k)
                        .key("mao-detail-open-session"),
                );
            }
        }
    }

    let failure_guidance = match &run.phase {
        MaoPhase::Failed { error } => Some(humanize_failure_reason(run, error, language)),
        MaoPhase::ChangesRequested { feedback, .. } if !feedback.trim().is_empty() => {
            Some(concise_excerpt(&clean_one_line(feedback), 240))
        }
        _ => None,
    };

    let guidance_input = note_for.map(|act| {
        let note_run_edit = run.id.clone();
        let note_run_submit = run.id.clone();
        TextInput::new(&s.orchestration.rework_note)
            .placeholder(if act == actions::Act::Resume {
                tr_ref(language, "Optional note for the agents when they resume…")
            } else {
                tr_ref(
                    language,
                    "Optional guidance for the next round (e.g. only fix high-priority items)…",
                )
            })
            .width(None)
            .on_edit(move |s: &mut UiState| {
                s.orchestration.rework_note_run = Some(note_run_edit.clone());
                &mut s.orchestration.rework_note
            })
            .on_submit(move |s: &mut UiState, _: &mut Tx| {
                s.orchestration.rework_note_run = Some(note_run_submit.clone());
                actions::press(s, &note_run_submit, act.clone());
            })
            .build(k)
            .key("mao-detail-rework-note")
            .w_full()
    });

    let elapsed_label = if run.is_active() {
        format_elapsed_short(run.created_ms, now)
    } else {
        Some(ago(run.updated_ms, now, language))
    };

    let goal_one_line = clean_one_line(&run.goal);
    let hero_card = col()
        .key("mao-decision-card")
        .w_full()
        .padding(if compact { 12.0 } else { 15.0 })
        .gap(8.0)
        .radius(k.radius.lg)
        .fill(hero_wash)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(phase_badge_for_run(k, run, language))
                .child(
                    text(detail_headline(
                        run,
                        &lead_name,
                        &reviewer_name,
                        code_task,
                        language,
                    ))
                    .font(k.ty.ui_medium)
                    .color(hero_ink)
                    .wrap()
                    .grow(1.0)
                    .min_w(120.0),
                )
                .children(elapsed_label.map(|t| {
                    text(t)
                        .font(k.ty.caption())
                        .color(k.c.text_faint)
                        .single_line()
                })),
        )
        .children((!goal_one_line.is_empty()).then(|| {
            text(format!("{}: {goal_one_line}", tr_ref(language, "Goal")))
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line()
                .truncate()
                .w_full()
        }))
        .children(failure_guidance.map(|msg| {
            text(msg)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap()
                .w_full()
        }))
        .children(guidance_input)
        .children(has_hero_actions.then_some(hero_actions))
        .children(actions::retry_choices(s, k, run));

    // Layer 2: Interactive Issues & Review Findings (promoted ABOVE files!).
    let findings_section = (!run.findings.is_empty()).then(|| {
        let high_n = run.findings.iter().filter(|f| f.severity == "high").count();
        let med_n = run
            .findings
            .iter()
            .filter(|f| f.severity != "high" && f.severity != "low")
            .count();
        let low_n = run.findings.iter().filter(|f| f.severity == "low").count();
        let active_sev = s.orchestration.finding_severity_filter;

        let mut sev_filters = row().gap(4.0).center_y().flex_wrap();
        let sev_choices: [(Option<&'static str>, String); 4] = [
            (
                None,
                format!("{} ({})", tr_ref(language, "All"), run.findings.len()),
            ),
            (
                Some("high"),
                format!("{} ({high_n})", tr_ref(language, "High")),
            ),
            (
                Some("medium"),
                format!("{} ({med_n})", tr_ref(language, "Medium")),
            ),
            (
                Some("low"),
                format!("{} ({low_n})", tr_ref(language, "Low")),
            ),
        ];
        for (sev_key, label) in sev_choices {
            if sev_key == Some("high") && high_n == 0 {
                continue;
            }
            if sev_key == Some("medium") && med_n == 0 {
                continue;
            }
            if sev_key == Some("low") && low_n == 0 {
                continue;
            }
            let is_on = active_sev == sev_key;
            sev_filters = sev_filters.child(
                Button::new(label)
                    .variant(if is_on {
                        ButtonVariant::Neutral
                    } else {
                        ButtonVariant::GhostMuted
                    })
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| {
                        s.orchestration.finding_severity_filter = sev_key;
                    })
                    .build(k)
                    .key(format!("mao-sev-filter-{}", sev_key.unwrap_or("all"))),
            );
        }

        let quick_select = (actionable && run.findings.len() > 1).then(|| {
            let rid_high = run.id.clone();
            let rid_all = run.id.clone();
            row()
                .gap(4.0)
                .center_y()
                .children((high_n > 0 && high_n < run.findings.len()).then(|| {
                    Button::new(tr_ref(language, "High only"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| select_high_findings_only(s, &rid_high))
                        .build(k)
                        .key("mao-findings-high-only")
                }))
                .child(
                    Button::new(tr_ref(language, "Select all"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| select_all_findings(s, &rid_all))
                        .build(k)
                        .key("mao-findings-select-all"),
                )
        });

        let mut box_col = col()
            .key("mao-findings-box")
            .w_full()
            .padding(14.0)
            .gap(8.0)
            .radius(k.radius.lg)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .flex_wrap()
                    .child(
                        text(tr_ref(language, "Review findings"))
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base),
                    )
                    .child(sev_filters)
                    .child(el().grow(1.0))
                    .children(quick_select),
            );

        let expanded_set = s.orchestration.expanded_findings.get(&run.id);
        for (idx, finding) in run.findings.iter().enumerate() {
            let sev_bucket = match finding.severity.as_str() {
                "high" => "high",
                "low" => "low",
                _ => "medium",
            };
            if active_sev.is_some_and(|want| want != sev_bucket) {
                continue;
            }
            let is_checked = excluded.is_none_or(|ex| !ex.contains(&idx));
            let is_expanded = expanded_set.is_some_and(|set| set.contains(&idx));
            let long_msg = finding.message.chars().count() > 190;
            let shown_msg = if long_msg && !is_expanded {
                concise_excerpt(&finding.message, 190)
            } else {
                finding.message.clone()
            };
            let (sev_fill, sev_border, sev_ink, sev_label) = match sev_bucket {
                "high" => (
                    k.c.danger.icon.alpha(0.14),
                    k.c.danger.icon.alpha(0.42),
                    k.c.danger.fg,
                    tr_ref(language, "High"),
                ),
                "low" => (
                    k.c.info.icon.alpha(0.12),
                    k.c.info.icon.alpha(0.32),
                    k.c.text_muted,
                    tr_ref(language, "Low"),
                ),
                _ => (
                    k.c.warning.icon.alpha(0.14),
                    k.c.warning.icon.alpha(0.42),
                    k.c.warning.fg,
                    tr_ref(language, "Medium"),
                ),
            };
            let sev_badge = el()
                .px(6.0)
                .py(1.0)
                .radius(k.radius.sm)
                .fill(sev_fill)
                .border(1.0, sev_border)
                .child(
                    text(sev_label)
                        .font(k.ty.small_medium)
                        .color(sev_ink)
                        .single_line(),
                );

            let rid_toggle = run.id.clone();
            let rid_expand = run.id.clone();
            let mut top_row = row().w_full().gap(8.0).center_y();
            if actionable {
                top_row = top_row.child(
                    el().key(format!("mao-finding-chk-{idx}"))
                        .px(4.0)
                        .py(2.0)
                        .radius(k.radius.sm)
                        .on_press(move |s: &mut UiState| {
                            toggle_finding_selected(s, &rid_toggle, idx)
                        })
                        .child(
                            text(if is_checked { "☑" } else { "☐" })
                                .font(k.ty.ui_medium)
                                .color(if is_checked {
                                    k.c.text_accent
                                } else {
                                    k.c.text_faint
                                }),
                        ),
                );
            }
            top_row = top_row.child(sev_badge).child(
                text(finding.location.clone())
                    .font(if code_task {
                        k.ty.mono
                    } else {
                        k.ty.small_medium
                    })
                    .color(if is_checked || !actionable {
                        k.c.text_base
                    } else {
                        k.c.text_faint
                    })
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            );
            if code_task {
                if let Some(ref target) = diff_target {
                    let t = target.clone();
                    top_row = top_row.child(
                        Button::new(tr_ref(language, "Diff"))
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut UiState| open_run_diff(s, &t))
                            .build(k)
                            .key(format!("mao-finding-diff-{idx}")),
                    );
                }
            }

            let mut item_col = col()
                .key(format!("mao-finding-{idx}"))
                .w_full()
                .px(10.0)
                .py(8.0)
                .gap(4.0)
                .radius(k.radius.md)
                .fill(if is_checked || !actionable {
                    k.c.layer_02
                } else {
                    k.c.layer_02.alpha(0.45)
                })
                .border(
                    1.0,
                    if is_checked && sev_bucket == "high" && actionable {
                        k.c.danger.icon.alpha(0.24)
                    } else {
                        k.c.border_weak.alpha(0.45)
                    },
                )
                .child(top_row)
                .child(
                    text(shown_msg)
                        .font(k.ty.small)
                        .color(if is_checked || !actionable {
                            k.c.text_muted
                        } else {
                            k.c.text_faint
                        })
                        .wrap()
                        .w_full(),
                );
            if long_msg {
                item_col = item_col.child(
                    row().w_full().child(
                        Button::new(if is_expanded {
                            tr_ref(language, "Show less")
                        } else {
                            tr_ref(language, "Show full detail")
                        })
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| {
                            toggle_finding_expanded(s, &rid_expand, idx)
                        })
                        .build(k)
                        .key(format!("mao-finding-more-{idx}")),
                    ),
                );
            }
            box_col = box_col.child(item_col);
        }
        box_col
    });

    // Layer 3: Deliverables (directory-grouped workspace changes + clean outcome summaries).
    let files_box = (code_task && !visible_files.is_empty()).then(|| {
        let repo_count = run.base_commits.len();
        let (adds, dels) = diff_totals(&visible_files);
        let groups = group_files_by_dir(&visible_files);
        let expanded_dirs = s.orchestration.expanded_file_groups.get(&run.id);

        let mut box_col = col()
            .key("mao-files-box")
            .w_full()
            .padding(14.0)
            .gap(6.0)
            .radius(k.radius.lg)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(format!(
                            "{} ({})",
                            tr_ref(language, "Workspace changes"),
                            visible_files.len()
                        ))
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .grow(1.0),
                    )
                    .children((repo_count > 1).then(|| {
                        Badge::new(format!("{repo_count} {}", tr_ref(language, "repos")))
                            .variant(BadgeVariant::Subtle)
                            .build(k)
                    }))
                    .child(
                        text(format!("+{adds}"))
                            .font(k.ty.small_medium)
                            .color(k.c.success.fg),
                    )
                    .child(
                        text(format!("-{dels}"))
                            .font(k.ty.small_medium)
                            .color(k.c.danger.fg),
                    ),
            );

        for (gidx, group) in groups.into_iter().enumerate() {
            let should_collapse = group.files.len() >= 4 && !group.dir.is_empty();
            let dir_open =
                !should_collapse || expanded_dirs.is_some_and(|set| set.contains(&group.dir));
            if should_collapse {
                let rid = run.id.clone();
                let dir_key = group.dir.clone();
                box_col = box_col.child(
                    row()
                        .key(format!("mao-file-dir-{gidx}"))
                        .w_full()
                        .px(8.0)
                        .py(6.0)
                        .gap(8.0)
                        .center_y()
                        .radius(k.radius.sm)
                        .fill(k.c.layer_02)
                        .on_press(move |s: &mut UiState| toggle_file_group(s, &rid, &dir_key))
                        .child(
                            crate::ui::art::directional_arrow(
                                s,
                                k,
                                12.0,
                                if dir_open {
                                    std::f32::consts::FRAC_PI_2
                                } else {
                                    0.0
                                },
                                k.c.icon_muted,
                            )
                            .a11y_hidden(),
                        )
                        .child(
                            text(group.dir.clone())
                                .font(k.ty.mono)
                                .color(k.c.text_base)
                                .truncate()
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(
                            Badge::new(format!(
                                "{} {}",
                                group.files.len(),
                                tr_ref(language, "files")
                            ))
                            .variant(BadgeVariant::Subtle)
                            .build(k),
                        )
                        .child(
                            text(format!("+{}", group.additions))
                                .font(k.ty.small_medium)
                                .color(k.c.success.fg),
                        )
                        .child(
                            text(format!("-{}", group.deletions))
                                .font(k.ty.small_medium)
                                .color(k.c.danger.fg),
                        ),
                );
            }
            if dir_open {
                for (fidx, file) in group.files.iter().enumerate() {
                    let mut frow = row()
                        .key(format!("mao-file-{gidx}-{fidx}"))
                        .w_full()
                        .pl(if should_collapse { 22.0 } else { 4.0 })
                        .pr(4.0)
                        .py(3.0)
                        .gap(8.0)
                        .center_y()
                        .child(
                            text(file.path.clone())
                                .font(k.ty.mono)
                                .color(k.c.text_base)
                                .truncate()
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(
                            text(format!("+{}", file.additions))
                                .font(k.ty.small_medium)
                                .color(k.c.success.fg),
                        )
                        .child(
                            text(format!("-{}", file.deletions))
                                .font(k.ty.small_medium)
                                .color(k.c.danger.fg),
                        );
                    if let Some(ref target) = diff_target {
                        let target = target.clone();
                        frow = frow.on_press(move |s: &mut UiState| open_run_diff(s, &target));
                    }
                    box_col = box_col.child(frow);
                }
            }
        }
        box_col
    });

    let has_lead_summary = !run.coder_summary.trim().is_empty();
    let clean_rev_summary = run.clean_review_summary();
    let has_review_summary = run.has_external_review()
        && !clean_rev_summary.is_empty()
        && !matches!(&run.phase, MaoPhase::Failed { error } if clean_rev_summary == error.trim());
    let summaries_row = (has_lead_summary || has_review_summary).then(|| {
        let mut container = if compact {
            col().key("mao-summaries").w_full().gap(8.0)
        } else {
            row().key("mao-summaries").w_full().gap(10.0).flex_wrap()
        };
        if has_lead_summary {
            let lead_md = full_or_saved_coder_summary(s, run);
            container = container.child(
                col()
                    .key("mao-coder-summary-card")
                    .grow(1.0)
                    .min_w(if compact { 0.0 } else { 220.0 })
                    .w_full()
                    .padding(14.0)
                    .gap(8.0)
                    .radius(k.radius.lg)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_weak)
                    .child(
                        text(tr_ref(language, "Summary"))
                            .font(k.ty.small_medium)
                            .color(k.c.text_faint),
                    )
                    .child(mao_summary_markdown(
                        k,
                        &format!("mao-coder-summary-md-{}", run.id),
                        &lead_md,
                    )),
            );
        }
        if has_review_summary {
            container = container.child(
                col()
                    .key("mao-review-summary-card")
                    .grow(1.0)
                    .min_w(if compact { 0.0 } else { 220.0 })
                    .w_full()
                    .padding(14.0)
                    .gap(8.0)
                    .radius(k.radius.lg)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_weak)
                    .child(
                        text(tr_ref(language, "Review summary"))
                            .font(k.ty.small_medium)
                            .color(k.c.text_faint),
                    )
                    .child(mao_summary_markdown(
                        k,
                        &format!("mao-review-summary-md-{}", run.id),
                        clean_rev_summary,
                    )),
            );
        }
        container
    });

    // Layer 4: Collapsible Execution & Routing Details (Developer X-Ray).
    let trace_open = details_expanded(s, run);
    let rid_trace = run.id.clone();
    let mut trace_agent_trail = row()
        .gap(5.0)
        .center_y()
        .child(agents::mark(&run.coder.agent, 12.0, s.dark))
        .child(
            text(lead_name.clone())
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line(),
        );
    if run.has_external_review() {
        trace_agent_trail = trace_agent_trail
            .child(text("→").font(k.ty.small).color(k.c.text_faint))
            .child(agents::mark(&run.reviewer.agent, 12.0, s.dark))
            .child(
                text(reviewer_name.clone())
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .single_line(),
            );
    }
    let trace_header = row()
        .key("mao-trace-toggle")
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .on_press(move |s: &mut UiState| toggle_details_expanded(s, &rid_trace, trace_open))
        .child(
            crate::ui::art::directional_arrow(
                s,
                k,
                12.0,
                if trace_open {
                    std::f32::consts::FRAC_PI_2
                } else {
                    0.0
                },
                k.c.icon_muted,
            )
            .a11y_hidden(),
        )
        .child(
            text(tr_ref(language, "Routing & step log"))
                .font(k.ty.small_medium)
                .color(k.c.text_base),
        )
        .child(trace_agent_trail)
        .children((!run.subtasks.is_empty()).then(|| {
            Badge::new(format!(
                "{} {}",
                run.subtasks.len(),
                tr_ref(language, "Delegated subtasks")
            ))
            .variant(BadgeVariant::Subtle)
            .build(k)
        }))
        .child(el().grow(1.0))
        .child(
            text(if trace_open {
                tr_ref(language, "Hide details")
            } else {
                tr_ref(language, "Show details")
            })
            .font(k.ty.small)
            .color(k.c.text_faint),
        );

    let mut trace_box = col()
        .key("mao-trace-box")
        .w_full()
        .radius(k.radius.lg)
        .fill(k.c.layer_01.alpha(0.45))
        .child(trace_header);

    if trace_open {
        let route_panel = run.route_decision.as_ref().and_then(|rd| {
            if rd.reason.is_empty() && rd.candidates.is_empty() {
                return None;
            }
            let mut box_col = col()
                .key("mao-detail-route")
                .w_full()
                .padding(10.0)
                .gap(6.0)
                .radius(k.radius.md)
                .fill(k.c.layer_02.alpha(0.50));
            if !rd.reason.is_empty() {
                box_col = box_col.child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .children(route_badge_el(k, rd, language))
                        .child(
                            text(format!(
                                "{} ({}ms)",
                                clean_one_line(&rd.reason),
                                rd.latency_ms
                            ))
                            .font(k.ty.small)
                            .color(k.c.text_muted)
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                        ),
                );
            }
            if let Some(strip) = candidate_health_strip(s, k, &rd.candidates, "detail") {
                box_col = box_col.child(strip);
            }
            Some(box_col)
        });

        let mut steps_col = col().w_full().gap(4.0);
        let coder_parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
            .then_some(run.coder_asid.as_str());
        for (idx, step) in run.steps.iter().enumerate() {
            // Avoid echoing the full user goal verbatim inside the step log.
            let mut trimmed_step = step.clone();
            if clean_one_line(&trimmed_step.detail) == clean_one_line(&run.goal) {
                trimmed_step.detail.clear();
            }
            steps_col = steps_col.child(step_row(k, idx, &trimmed_step, coder_parent));
        }

        let raw_error_box = match &run.phase {
            MaoPhase::Failed { error } if !error.trim().is_empty() => Some(
                col()
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .gap(3.0)
                    .radius(k.radius.md)
                    .fill(k.c.layer_02.alpha(0.60))
                    .child(
                        text(tr_ref(language, "Technical detail"))
                            .font(k.ty.small_medium)
                            .color(k.c.danger.fg),
                    )
                    .child(
                        text(error.clone())
                            .font(k.ty.mono)
                            .color(k.c.text_muted)
                            .wrap()
                            .w_full(),
                    ),
            ),
            _ => None,
        };

        let trace_body = col()
            .w_full()
            .px(12.0)
            .pb(12.0)
            .pt(2.0)
            .gap(10.0)
            .children(route_panel)
            .children(raw_error_box)
            .children((!run.steps.is_empty()).then(|| {
                col()
                    .w_full()
                    .gap(5.0)
                    .child(
                        text(tr_ref(language, "Pipeline timeline"))
                            .font(k.ty.caption())
                            .color(k.c.text_faint),
                    )
                    .child(steps_col)
            }));
        trace_box = trace_box.child(trace_body);
    }

    let rail = pipeline_rail(s, k, run, &coder_live, &rev_live, language);

    col()
        .key(format!("mao-detail-body-{}", run.id))
        .w_full()
        .padding(if compact { 12.0 } else { 20.0 })
        .gap(if compact { 10.0 } else { 14.0 })
        .child(detail_header)
        .child(hero_card)
        .child(rail)
        .child(items_view::panel(s, k, run))
        .children(summaries_row)
        .children(advisor_box_el(s, k, run, language, "detail"))
        .children(findings_section)
        .children(files_box)
        .child(trace_box)
}
