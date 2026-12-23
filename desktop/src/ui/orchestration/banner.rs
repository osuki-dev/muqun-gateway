//! Per-session live status banner.

use super::*;

/// Ultra-slim single-row (~34px) per-session / per-tile MAO live status strip.
/// Never echoes the prompt or internal routing/cache logs inside the chat area;
/// detailed orchestration inspection opens cleanly in the MAO Inspector window.
pub fn session_banner_for(s: &UiState, k: &Kit, asid: &str, compact: bool) -> Option<El> {
    if !plugin_enabled(s) {
        return None;
    }
    let Some(run) = s.orchestration.run_for_session(asid) else {
        return quota_exhausted_banner_for(s, k, asid, compact);
    };
    if !run.is_active() && s.orchestration.dismissed_runs.contains(&run.id) {
        return quota_exhausted_banner_for(s, k, asid, compact);
    }
    let language = s.cfg.general.language;
    if asid != run.coder_asid {
        let item = run
            .v2
            .items
            .iter()
            .find(|item| item.asid.as_deref() == Some(asid));
        let sub = run
            .subtasks
            .iter()
            .find(|sub| sub.asid.as_deref() == Some(asid));
        let agent = item
            .and_then(|item| item.agent.as_ref())
            .map(|agent| agent.agent.as_str())
            .or_else(|| sub.and_then(|sub| sub.agent()))
            .unwrap_or_default();
        let state = item
            .map(|item| item.state.as_str())
            .or_else(|| sub.map(|sub| sub.state.as_str()))
            .unwrap_or("unknown");
        let title = sub
            .map(|sub| sub.title.as_str())
            .or_else(|| item.map(|item| item.title.as_str()))
            .unwrap_or("");
        let run_id = run.id.clone();
        return Some(
            row()
                .key("mao-bot-banner")
                .w_full()
                .px(10.0)
                .py(5.0)
                .gap(6.0)
                .center_y()
                .on_press(move |s: &mut UiState| open_run_inspector(s, &run_id))
                .child(agents::mark(agent, 11.0, s.dark))
                .child(
                    text(format!(
                        "{} · {}",
                        tr_ref(language, "Bot"),
                        items_view::word(language, state)
                    ))
                    .font(k.ty.caption())
                    .color(k.c.text_muted),
                )
                .child(
                    text(items_view::label(title, 100))
                        .font(k.ty.caption())
                        .color(k.c.text_faint)
                        .single_line()
                        .truncate()
                        .min_w(0.0)
                        .grow(1.0),
                ),
        );
    }
    let is_reviewer_view = run.reviewer_asid.as_deref() == Some(asid);
    let accent = phase_color(k, &run.phase);

    let coder_name = s.agent_name(&run.coder.agent);
    let reviewer_name = s.agent_name(&run.reviewer.agent);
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

    let (pill_label, pill_status) = pill(run, language);
    let (p_fill, _p_border, p_ink) = gate_status_colors(k, pill_status);
    let open_id_pill = run.id.clone();
    let phase_pill = row()
        .key("mao-banner-phase")
        .h(22.0)
        .px(8.0)
        .center_y()
        .gap(5.0)
        .radius(k.radius.md)
        .fill(p_fill)
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut UiState| open_run_inspector(s, &open_id_pill))
        .child(el().size(6.0, 6.0).radius(3.0).fill(accent))
        .child(
            text(pill_label)
                .font(k.ty.small_medium)
                .color(p_ink)
                .single_line(),
        );

    let elapsed = run
        .is_active()
        .then(|| format_elapsed_short(run.created_ms, now_ms()))
        .flatten();
    let live_summary = banner_summary(s, run, compact, &coder_live, &rev_live);

    let summary_with_time = match elapsed {
        Some(dur) if !compact => format!("{live_summary} · {dur}"),
        _ => live_summary,
    };

    let mut right_actions = row().gap(5.0).center_y();
    if rev_live.waiting_attention {
        if let Some(ref rev_id) = run.reviewer_asid {
            let target = rev_id.clone();
            let parent = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
                .then(|| run.coder_asid.clone());
            let rev_agent = run.reviewer.agent.clone();
            right_actions = right_actions.child(
                Button::new(format!(
                    "{} · {reviewer_name}",
                    tr_ref(language, "Waiting for approval")
                ))
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| {
                    s.remember_subagent_context_with_agent(
                        &target,
                        parent.as_deref(),
                        (!rev_agent.is_empty()).then_some(rev_agent.as_str()),
                    );
                    s.open_session(&target);
                })
                .build(k)
                .key("mao-banner-attn-rev")
                .border(1.0, k.c.warning.icon.alpha(0.55)),
            );
        }
    } else if coder_live.waiting_attention
        && is_reviewer_view
        && !run.coder_asid.starts_with("new-")
    {
        let target = run.coder_asid.clone();
        right_actions = right_actions.child(
            Button::new(format!(
                "{} · {coder_name}",
                tr_ref(language, "Waiting for approval")
            ))
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut UiState| s.open_session(&target))
            .build(k)
            .key("mao-banner-attn-coder")
            .border(1.0, k.c.warning.icon.alpha(0.55)),
        );
    }

    if !compact && !run.subtasks.is_empty() {
        for (w_idx, sub) in run.subtasks.iter().take(3).enumerate() {
            let w_agent = sub.agent().unwrap_or_default();
            let w_name = bot_name(s, sub);
            let w_working = matches!(sub.state.as_str(), "working" | "dispatching" | "queued");
            let w_failed = matches!(sub.state.as_str(), "failed" | "cancelled");
            let dot_color = if w_working {
                k.c.text_accent
            } else if w_failed {
                k.c.danger.icon
            } else {
                k.c.success.icon
            };
            let run_id_inspect = run.id.clone();
            let sub_asid = sub.asid.clone();
            let parent_asid = (!run.coder_asid.is_empty() && !run.coder_asid.starts_with("new-"))
                .then(|| run.coder_asid.clone());
            let sub_agent_owned = sub.agent_id.clone();
            right_actions = right_actions.child(
                row()
                    .key(format!("mao-banner-worker-{w_idx}"))
                    .h(22.0)
                    .px(7.0)
                    .gap(4.0)
                    .center_y()
                    .radius(k.radius.md)
                    .fill(if w_working {
                        k.c.bg_accent.alpha(if s.dark { 0.18 } else { 0.10 })
                    } else {
                        k.c.layer_02.alpha(0.65)
                    })
                    .cursor(rune::Cursor::Pointer)
                    .help(clean_one_line(&sub.goal))
                    .on_press(move |s: &mut UiState, tx: &mut Tx| {
                        if let Some(ref child_id) = sub_asid {
                            s.remember_subagent_context_with_agent(
                                child_id,
                                parent_asid.as_deref(),
                                sub_agent_owned.as_deref(),
                            );
                            let mods = tx.mods();
                            if mods.ctrl || mods.cmd || mods.alt || mods.shift {
                                s.open_in_tile(child_id);
                            } else {
                                s.open_session(child_id);
                            }
                        } else {
                            open_run_inspector(s, &run_id_inspect);
                        }
                    })
                    .child(el().size(5.0, 5.0).radius(2.5).fill(dot_color))
                    .child(agents::mark(w_agent, 11.0, s.dark))
                    .child(
                        text(w_name)
                            .font(k.ty.caption())
                            .color(if w_working {
                                k.c.text_accent
                            } else {
                                k.c.text_muted
                            })
                            .single_line(),
                    ),
            );
        }
    }

    let visible_banner_files = run.workspace_files();
    if !compact && !visible_banner_files.is_empty() && !run.coder_asid.starts_with("new-") {
        let (adds, dels) = diff_totals(&visible_banner_files);
        let diff_target = run.coder_asid.clone();
        let files_count = visible_banner_files.len();
        right_actions = right_actions.child(
            row()
                .key("mao-banner-files-chip")
                .h(22.0)
                .px(7.0)
                .gap(4.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_02.alpha(0.65))
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut UiState| open_run_diff(s, &diff_target))
                .child(
                    text(format!("{files_count}"))
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted),
                )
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
    }

    let place = if compact {
        actions::Place::BannerCompact
    } else {
        actions::Place::Banner
    };
    right_actions = right_actions.children(actions::buttons(s, k, run, place));

    let inspect_id = run.id.clone();
    right_actions = right_actions.child(
        Button::new(if compact {
            "↗".to_string()
        } else {
            format!("{} ↗", tr_ref(language, "Inspector"))
        })
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help(tr(language, "Open Shepherd Inspector"))
        .on_press(move |s: &mut UiState| open_run_inspector(s, &inspect_id))
        .build(k)
        .key("mao-banner-window"),
    );

    if !run.is_active() {
        let dismiss_id = run.id.clone();
        right_actions = right_actions.child(
            super::icons::header_button(k.glyph.close, tr_ref(language, "Dismiss"))
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| {
                    s.orchestration.dismissed_runs.insert(dismiss_id.clone());
                })
                .build(k)
                .key("mao-banner-dismiss"),
        );
    }

    let bar = row()
        .w_full()
        .h(34.0)
        .px(if compact { 10.0 } else { 14.0 })
        .gap(8.0)
        .center_y()
        .child(phase_pill)
        .child(
            text(summary_with_time)
                .font(k.ty.small)
                .color(if matches!(run.phase, MaoPhase::Failed { .. }) {
                    k.c.danger.fg
                } else if matches!(run.phase, MaoPhase::ChangesRequested { .. }) {
                    k.c.warning.fg
                } else {
                    k.c.text_muted
                })
                .single_line()
                .truncate()
                .grow(1.0)
                .min_w(24.0),
        )
        .child(right_actions);

    Some(bar.key(format!("mao-banner-{asid}-{}", run.id)))
}

/// The banner's line for where `run` stands, in the desktop's language.
pub(super) fn banner_summary(
    s: &UiState,
    run: &MaoRun,
    compact: bool,
    coder_live: &AgentLiveSnapshot,
    rev_live: &AgentLiveSnapshot,
) -> String {
    let language = s.cfg.general.language;
    let coder_name = s.agent_name(&run.coder.agent);
    let reviewer_name = s.agent_name(&run.reviewer.agent);
    let phase = match shown(run, language) {
        Shown::Phase(phase) => phase,
        Shown::Text(text) => return clean_one_line(&text),
    };
    clean_one_line(&if run.advisor_running {
        let adv_name = run
            .advisor_agent
            .as_deref()
            .map(|a| s.agent_name(a))
            .unwrap_or_else(|| tr(language, "Advisor"));
        format!("{adv_name} · {}", tr_ref(language, "Advisor consulting…"))
    } else if matches!(phase, MaoPhase::Reviewing { .. }) {
        let rev_model = role_model_short(s, &run.reviewer);
        let who = match rev_model {
            Some(m) if !compact => format!("{reviewer_name} ({m})"),
            _ => reviewer_name.clone(),
        };
        format!("{who} · {}", rev_live.activity_line)
    } else if matches!(phase, MaoPhase::Coding { .. }) {
        if let Some(running) = run
            .subtasks
            .iter()
            .find(|t| matches!(t.state.as_str(), "working" | "dispatching"))
        {
            let name = running
                .agent_id
                .as_deref()
                .map(|a| s.agent_name(a))
                .unwrap_or_else(|| running.kind.clone());
            match running.machine.as_deref().filter(|m| !m.is_empty()) {
                Some(m) => format!("[{}] {name} · {}", s.computer_short_name(m), running.title),
                None => format!("{name} · {}", running.title),
            }
        } else {
            let lead_model = role_model_short(s, &run.coder);
            let who = match lead_model {
                Some(m) if !compact => format!("{coder_name} ({m})"),
                _ => coder_name.clone(),
            };
            if compact {
                coder_live.activity_line.clone()
            } else {
                format!("{who} · {}", coder_live.activity_line)
            }
        }
    } else if matches!(phase, MaoPhase::ChangesRequested { .. }) {
        if !run.findings.is_empty() {
            let high = run.findings.iter().filter(|f| f.severity == "high").count();
            if high > 0 {
                format!(
                    "{} {} ({high} {})",
                    run.findings.len(),
                    tr_ref(language, "issues"),
                    tr_ref(language, "high priority")
                )
            } else {
                format!("{} {}", run.findings.len(), tr_ref(language, "issues"))
            }
        } else {
            phase_summary_line(run, &phase, &coder_name, &reviewer_name, language)
        }
    } else if let MaoPhase::Failed { error } = &phase {
        humanize_failure_reason(run, error, language)
    } else {
        phase_summary_line(run, &phase, &coder_name, &reviewer_name, language)
    })
}

/// What the banner and the inspector headline word: the situation the
/// gateway names in `attention.code`, or the run's phase when it sends none.
pub(super) enum Shown {
    /// Worded as the desktop words this phase.
    Phase(MaoPhase),
    /// A situation that is not a phase, or the gateway's English line for a
    /// `code` this desktop does not know.
    Text(String),
}

pub(super) fn shown(run: &MaoRun, language: Language) -> Shown {
    let Some(attention) = run.attention.as_ref() else {
        return Shown::Phase(run.phase.clone());
    };
    let params = &attention.params;
    let round = params
        .round
        .and_then(|round| u8::try_from(round).ok())
        .unwrap_or(run.round);
    Shown::Phase(match attention.code.as_str() {
        "working" => MaoPhase::Coding { round },
        "reviewing" => MaoPhase::Reviewing { round },
        "changes_requested" => MaoPhase::ChangesRequested {
            round,
            feedback: run.review_summary.clone(),
        },
        // `line` is only the first line of the error, cut short: the run's
        // own error, when it has one (not the bare placeholder), keeps what
        // the explanation keys on.
        "failed" => match &run.phase {
            MaoPhase::Failed { error } if !matches!(error.trim(), "" | "Failed") => {
                run.phase.clone()
            }
            _ => MaoPhase::Failed {
                error: gateway_text(&attention.line),
            },
        },
        "approved" | "completed_model_led" => MaoPhase::Approved {
            round: run.round,
            summary: run.review_summary.clone(),
        },
        "cancelled" => MaoPhase::Cancelled,
        "waiting_children" => {
            let count = params.count.unwrap_or(0).to_string();
            return Shown::Text(
                tr(language, "Waiting for {count} sub-task(s)").replace("{count}", &count),
            );
        }
        "waiting_answer" => {
            return Shown::Text(tr(language, "A session is waiting for your answer"))
        }
        code => {
            if let Some(text) = worded(code, params, run, language) {
                return Shown::Text(text);
            }
            match gateway_text(&attention.line) {
                line if line.is_empty() => run.phase.clone(),
                line => return Shown::Text(line),
            }
        }
    })
}

fn short_item_failure_reason(run: &MaoRun, item_id: Option<&str>) -> Option<String> {
    let raw = item_id.and_then(|id| {
        run.v2
            .items
            .iter()
            .find(|it| it.task_id == id)
            .and_then(|it| it.status.reason.as_deref())
            .or_else(|| {
                run.subtasks
                    .iter()
                    .find(|sub| sub.task_id == id)
                    .and_then(|sub| sub.summary.as_deref())
            })
    })?;
    let clean = gateway_text(raw);
    if matches!(clean.as_str(), "" | "Failed" | "failed" | "it failed.") {
        return None;
    }
    const MAX_REASON: usize = 72;
    if clean.chars().count() <= MAX_REASON {
        Some(clean)
    } else {
        let mut cut: String = clean.chars().take(MAX_REASON - 1).collect();
        cut.push('…');
        Some(cut)
    }
}

/// The desktop's words for a step-2 `attention.code`; `None` for a code it
/// does not know.
fn worded(
    code: &str,
    params: &MaoAttentionParams,
    run: &MaoRun,
    language: Language,
) -> Option<String> {
    let param = |value: &Option<String>| {
        value
            .as_deref()
            .map(gateway_text)
            .filter(|text| !text.is_empty())
    };
    let (title, command, agent) = (
        param(&params.title),
        param(&params.command),
        param(&params.agent),
    );
    Some(match code {
        "pausing" => tr(language, "Pausing after the current turn"),
        "paused" => tr(language, "Paused"),
        "frozen" => tr(language, "Frozen: every agent is stopped"),
        "waiting_quota" => match params.resets_at_ms {
            Some(at) => format!(
                "{} · {}",
                tr_ref(language, "Waiting for quota"),
                super::parts::context::format_reset_time(language, at, now_ms())
            ),
            None => tr(language, "Waiting for quota"),
        },
        "quota_exhausted" => tr(
            language,
            "Out of quota. Resume when an agent has quota again",
        ),
        "item_failed" => {
            let v2_failed = run
                .v2
                .items
                .iter()
                .filter(|it| it.status.kind == "failed")
                .count();
            let sub_failed = run
                .subtasks
                .iter()
                .filter(|sub| sub.state == "failed")
                .count();
            let failed_count = v2_failed.max(sub_failed);
            let mut base = match title.as_deref() {
                Some(t) if failed_count > 1 => format!(
                    "{} (1/{failed_count})",
                    tr(language, "Task failed: {title}").replace("{title}", t)
                ),
                Some(t) => tr(language, "Task failed: {title}").replace("{title}", t),
                None => tr(language, "A task failed"),
            };
            if let Some(reason) = short_item_failure_reason(run, params.item.as_deref()) {
                if title.as_deref().is_none_or(|t| !reason.contains(t)) {
                    base.push_str(" — ");
                    base.push_str(&reason);
                }
            }
            base
        }
        "verifying" => tr(language, "Running verification"),
        "verify_failed" => match command {
            Some(command) => {
                tr(language, "Verification failed: {command}").replace("{command}", &command)
            }
            None => tr(language, "Verification failed"),
        },
        "taking_over" => tr(language, "{agent} is taking over {title}")
            .replace("{agent}", agent.as_deref().unwrap_or("Bot"))
            .replace("{title}", title.as_deref().unwrap_or_default()),
        "completed" => tr(language, "Completed"),
        "completed_unverified" => tr(language, "Completed, not verified"),
        "completed_self_reviewed" => tr(language, "Completed, not independently reviewed"),
        _ => return None,
    })
}

/// Longest gateway-written text drawn, in characters.
const GATEWAY_TEXT_CHARS: usize = 160;

/// Text the gateway or a model wrote, made safe to draw: one line, no
/// control or invisible formatting characters, at most
/// [`GATEWAY_TEXT_CHARS`] characters.
pub(super) fn gateway_text(raw: &str) -> String {
    let invisible = |c: char| {
        matches!(c,
            '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{180E}'
            | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
            | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}' | '\u{E0100}'..='\u{E01EF}'
            | '\u{3164}' | '\u{FFA0}' | '\u{1D173}'..='\u{1D17A}')
    };
    let spaced: String = raw
        .chars()
        .filter(|c| !invisible(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= GATEWAY_TEXT_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(GATEWAY_TEXT_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// The run's short label and status (`running`, `completed`, `warning`,
/// `failed` or `idle`) for its pill and badge, from the same [`shown`] as
/// its line, so the two never disagree.
pub(super) fn pill(run: &MaoRun, language: Language) -> (String, &'static str) {
    match shown(run, language) {
        Shown::Phase(MaoPhase::Coding { round }) => {
            let label = if run.subtasks.is_empty() {
                format!("{} #{round}", tr_ref(language, "Coding"))
            } else {
                let done = run
                    .subtasks
                    .iter()
                    .filter(|t| matches!(t.state.as_str(), "done" | "idle_unconfirmed"))
                    .count();
                format!(
                    "{} {done}/{}",
                    tr_ref(language, "Subtasks"),
                    run.subtasks.len()
                )
            };
            (label, "running")
        }
        Shown::Phase(MaoPhase::Reviewing { round }) => (
            format!("{} {round}/{}", tr_ref(language, "Review"), run.max_rounds),
            "running",
        ),
        Shown::Phase(MaoPhase::Approved { .. }) => (tr(language, "Done"), "completed"),
        Shown::Phase(MaoPhase::ChangesRequested { round, .. }) => (
            format!(
                "{} {round}/{}",
                tr_ref(language, "Needs fix"),
                run.max_rounds
            ),
            "warning",
        ),
        Shown::Phase(MaoPhase::Failed { .. }) => (tr(language, "Failed"), "failed"),
        Shown::Phase(MaoPhase::Cancelled) => (tr(language, "Stopped"), "idle"),
        Shown::Text(_) => {
            let state = run.attention.as_ref().map_or("", |a| a.state.as_str());
            match state {
                "waiting_children" => (tr(language, "Subtasks"), "running"),
                "paused" => (tr(language, "Paused"), "idle"),
                "waiting_quota" => (tr(language, "Waiting for quota"), "warning"),
                "needs_you" => (tr(language, "Needs you"), "warning"),
                "done" => (tr(language, "Done"), "completed"),
                "failed" => (tr(language, "Failed"), "failed"),
                "cancelled" => (tr(language, "Stopped"), "idle"),
                _ => (tr(language, "Running"), "running"),
            }
        }
    }
}

pub(super) fn phase_summary_line(
    run: &MaoRun,
    phase: &MaoPhase,
    coder_name: &str,
    reviewer_name: &str,
    language: Language,
) -> String {
    let has_rev = run.has_external_review();
    match phase {
        MaoPhase::Coding { round } if *round == 1 => {
            if has_rev {
                format!(
                    "{coder_name} {}",
                    tr_ref(
                        language,
                        "is implementing the task; code review starts automatically once idle."
                    )
                )
            } else {
                format!(
                    "{coder_name} {}",
                    tr_ref(language, "is working on your goal.")
                )
            }
        }
        MaoPhase::Coding { round } => format!(
            "{} #{round}/{} · {coder_name} {}",
            tr_ref(language, "Rework"),
            run.max_rounds,
            tr_ref(language, "is fixing issues raised by code review.")
        ),
        MaoPhase::Reviewing { round } => format!(
            "{} #{round}/{} · {reviewer_name} {}",
            tr_ref(language, "Code review"),
            run.max_rounds,
            tr_ref(language, "is inspecting changed files and diff.")
        ),
        MaoPhase::Approved { .. } => {
            let lead_sum = clean_one_line(&run.coder_summary);
            if lead_sum.is_empty() {
                format!("{coder_name} · {}", tr_ref(language, "Completed"))
            } else {
                lead_sum
            }
        }
        MaoPhase::ChangesRequested { round, feedback } => {
            format!("{reviewer_name} · #{round}: {feedback}")
        }
        MaoPhase::Failed { error } => error.clone(),
        MaoPhase::Cancelled => tr(language, "Shepherd stopped."),
    }
}

pub(super) fn clean_one_line(raw: &str) -> String {
    let mut parts = Vec::new();
    for line in raw.lines() {
        let stripped = line
            .trim()
            .trim_start_matches('#')
            .trim_start_matches('-')
            .trim_start_matches('*')
            .trim();
        if stripped.is_empty() {
            continue;
        }
        parts.push(stripped.replace("**", "").replace('`', ""));
    }
    parts
        .join(" · ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn step_row(k: &Kit, idx: usize, step: &MaoStep, coder_parent: Option<&str>) -> El {
    let dot_color = match step.status {
        "running" => k.c.text_accent,
        "completed" => k.c.success.icon,
        "warning" => k.c.warning.icon,
        "failed" => k.c.danger.icon,
        _ => k.c.text_faint,
    };
    let clean_detail = clean_one_line(&step.detail);
    let mut item = row()
        .key(format!("mao-step-{idx}-{}", step.round))
        .w_full()
        .h(28.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.sm)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak.alpha(0.45))
        .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
        .child(
            text(step.title.clone())
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .single_line(),
        )
        .child(
            text(clean_detail)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line()
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    if let Some(asid) = &step.asid {
        if !asid.starts_with("new-") {
            let target = asid.clone();
            let is_child = matches!(step.kind, MaoStepKind::Review | MaoStepKind::Advisor);
            let parent = coder_parent.map(str::to_owned);
            item = item.on_press(move |s: &mut UiState| {
                if is_child {
                    s.remember_subagent_context(&target, parent.as_deref());
                }
                s.open_session(&target);
            });
        }
    }
    item
}

pub(super) fn phase_color(k: &Kit, phase: &MaoPhase) -> Color {
    match phase {
        MaoPhase::Coding { .. } => k.c.text_accent,
        MaoPhase::Reviewing { .. } => k.c.info.icon,
        MaoPhase::Approved { .. } => k.c.success.icon,
        MaoPhase::ChangesRequested { .. } => k.c.warning.icon,
        MaoPhase::Failed { .. } => k.c.danger.icon,
        MaoPhase::Cancelled => k.c.text_faint,
    }
}

pub(super) fn phase_badge_for_run(k: &Kit, run: &MaoRun, language: Language) -> El {
    let (label, status) = pill(run, language);
    let variant = match status {
        "running" => BadgeVariant::Accent,
        "failed" | "idle" => BadgeVariant::Subtle,
        _ => BadgeVariant::Neutral,
    };
    Badge::new(label).variant(variant).build(k)
}
