//! The run's work items and its two quality gates, drawn inside the run
//! inspector from `run.v2` only. Collapsed by default.

use super::*;

fn open_key(run_id: &str) -> String {
    format!("items:{run_id}")
}

/// Whether the gateway sent anything this panel would draw.
fn has_content(v2: &MaoV2) -> bool {
    let g = &v2.gates;
    !v2.items.is_empty()
        || !g.runs.is_empty()
        || g.reviewer.is_some()
        || g.verdict.is_some()
        || g.verification != "pending"
        || g.review != "pending"
}

pub(super) fn panel(s: &UiState, k: &Kit, run: &MaoRun) -> El {
    let v2 = &run.v2;
    if !has_content(v2) {
        // Out of flow, so the inspector's gap does not open around it.
        return el().absolute(0.0, 0.0);
    }
    let language = s.cfg.general.language;
    let key = open_key(&run.id);
    let open = s.orchestration.expanded_turns.contains(&key);

    let header = row()
        .key("mao-items-toggle")
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .on_press(move |s: &mut UiState| {
            if !s.orchestration.expanded_turns.remove(&key) {
                s.orchestration.expanded_turns.insert(key.clone());
            }
        })
        .child(
            crate::ui::art::directional_arrow(
                s,
                k,
                12.0,
                if open {
                    std::f32::consts::FRAC_PI_2
                } else {
                    0.0
                },
                k.c.icon_muted,
            )
            .a11y_hidden(),
        )
        .child(
            text(tr_ref(language, "Quality gates"))
                .font(k.ty.small_medium)
                .color(k.c.text_base),
        )
        .child(el().grow(1.0))
        .child(gate_chip(
            k,
            tr_ref(language, "Verification"),
            &v2.gates.verification,
            language,
        ))
        .child(gate_chip(
            k,
            tr_ref(language, "Review"),
            &v2.gates.review,
            language,
        ));

    let mut panel = col()
        .key(format!("mao-items-{}", run.id))
        .w_full()
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .child(header);
    if open {
        let mut body = col().w_full().px(12.0).pb(12.0).pt(2.0).gap(10.0);
        body = body.child(gates_block(s, k, &v2.gates, language));
        panel = panel.child(body);
    }
    panel
}

pub(super) fn participants(s: &UiState, k: &Kit, run: &MaoRun) -> El {
    let language = s.cfg.general.language;
    let mut rows = col().key("mao-participants").w_full().gap(4.0);
    for (idx, item) in run.v2.items.iter().enumerate() {
        rows = rows.child(item_row(s, k, run, &run.v2, idx, item, language));
    }
    if run.v2.items_truncated > 0 {
        rows = rows.child(more_not_shown(k, run.v2.items_truncated, language));
    }
    section(
        k,
        &format!(
            "{} ({})",
            tr_ref(language, "Participants"),
            item_count(&run.v2)
        ),
        rows,
    )
}

/// Items in the run, counting those the parse left out.
pub(super) fn item_count(v2: &MaoV2) -> u64 {
    (v2.items.len() as u64).saturating_add(v2.items_truncated)
}

/// The most attempt or file rows drawn for one item.
const ROWS_PER_ITEM: usize = 20;

/// How many of a list are not drawn: those past `drawn` plus those the parse
/// already left out.
fn hidden(len: usize, drawn: usize, truncated: u64) -> u64 {
    (len.saturating_sub(drawn) as u64).saturating_add(truncated)
}

fn more_not_shown(k: &Kit, n: u64, language: Language) -> El {
    text(format!("+{n} {}", tr_ref(language, "more not shown")))
        .font(k.ty.caption())
        .color(k.c.text_faint)
}

fn section(k: &Kit, title: &str, content: El) -> El {
    col()
        .w_full()
        .gap(5.0)
        .child(
            text(title.to_string())
                .font(k.ty.caption())
                .color(k.c.text_faint),
        )
        .child(content)
}

/// Text from the gateway or a model, made safe for a one-line label: no
/// control characters, no bidi or zero-width format characters, no line
/// breaks, at most `max` characters.
pub(super) fn label(raw: &str, max: usize) -> String {
    let visible: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|&c| !invisible(c))
        .collect();
    let line = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Format (`Cf`) characters, tag characters, variation selectors and the
/// blank fillers: nothing a label should carry.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E007F}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

/// The session behind an item's `asid`, as `(computer, asid)`, when it may be
/// opened: the id has a session id's shape and that session is already known
/// on the run's computer, which is where it opens. The view's id alone is
/// never trusted.
pub(super) fn openable_session(
    s: &UiState,
    run: &MaoRun,
    asid: Option<&str>,
) -> Option<(String, String)> {
    let id = asid?;
    let shaped = (1..=128).contains(&id.len())
        && !id.starts_with("new-")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !shaped {
        return None;
    }
    let computer = crate::config::normalize_active_computer(&run.computer);
    let sessions = if computer == s.current_computer() {
        Some(&s.sessions)
    } else {
        s.computer_data.get(&computer).map(|d| &d.sessions)
    };
    sessions?
        .iter()
        .any(|info| info.asid.0 == id && !info.deleted)
        .then(|| (computer, id.to_string()))
}

/// The cap for a name, a branch or a file path.
const SHORT: usize = 120;
/// The cap for a title, a summary or a note.
const LONG: usize = 400;

/// Roles, states, kinds and gate statuses the Desktop knows are translated;
/// anything else gets one neutral word, never the raw text.
pub(super) fn word(language: Language, raw: &str) -> String {
    let english = match raw {
        "lead" => "Lead",
        "bot" => return "Bot".into(),
        "review" => "Review",
        "verify" => "Verification",
        "held" => "Waiting to start",
        "running" => "Running",
        "between" => "Between attempts",
        "settled" => "Finished",
        "done" => "Done",
        "cancelled" => "Cancelled",
        "failed" => "Failed",
        "skipped" => "Skipped",
        "pending" => "Pending",
        "passed" => "Passed",
        "unverified" => "Not verified",
        "not_independent" => "Not independently reviewed",
        "changes_requested" => "Changes requested",
        "pass" => "Passed",
        "completed" => "Completed",
        "quota" => "Out of quota",
        "taken_over" => "Taken over",
        "interrupted" => "Interrupted",
        "merged" => "Merged",
        "conflict" => "Merge conflict",
        "kept" => "Kept apart",
        "working" => "Working",
        "waiting" => "Waiting",
        "dispatching" => "Starting",
        // The task list's word for a turn that ended without confirmation.
        "idle_unconfirmed" => "Awaiting confirmation",
        _ => "Other",
    };
    tr(language, english)
}

fn severity_word(language: Language, raw: &str) -> String {
    let english = match raw {
        "critical" => "Critical",
        "high" => "High",
        "medium" => "Medium",
        "low" => "Low",
        "info" => "Info",
        _ => "Note",
    };
    tr(language, english)
}

fn status_color(k: &Kit, status: &str) -> Color {
    match status {
        "running" => k.c.text_accent,
        "passed" | "pass" | "settled" | "done" | "merged" => k.c.success.icon,
        "failed" | "conflict" => k.c.danger.icon,
        "unverified" | "not_independent" | "changes_requested" | "between" | "idle_unconfirmed" => {
            k.c.warning.icon
        }
        _ => k.c.text_faint,
    }
}

pub(super) fn gate_chip(k: &Kit, label: &str, status: &str, language: Language) -> El {
    row()
        .gap(5.0)
        .center_y()
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(status_color(k, status)),
        )
        .child(
            text(format!("{label} · {}", word(language, status)))
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line(),
        )
}

/// `agent · model` for a spec the gateway sent.
fn agent_label(s: &UiState, agent: &str, model: Option<&str>, variant: Option<&str>) -> String {
    let name = s.agent_name(agent);
    let model = model.map(str::trim).filter(|m| !m.is_empty()).map(|m| {
        let (provider_id, model_id) = m.split_once('/').unwrap_or(("", m));
        ModelRef {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            variant: variant.filter(|v| !v.trim().is_empty()).map(str::to_string),
        }
    });
    let role = MaoRole {
        agent: agent.into(),
        model,
        machine: None,
    };
    let shown = match role_model_short(s, &role) {
        Some(m) => format!("{name} · {m}"),
        None => name,
    };
    label(&shown, SHORT)
}

fn caption(k: &Kit, line: String) -> El {
    text(line)
        .font(k.ty.caption())
        .color(k.c.text_muted)
        .wrap()
        .w_full()
}

fn item_row(
    s: &UiState,
    k: &Kit,
    run: &MaoRun,
    v2: &MaoV2,
    idx: usize,
    item: &MaoItem,
    language: Language,
) -> El {
    let mut title = word(
        language,
        if item.role == "review" {
            "bot"
        } else {
            &item.role
        },
    );
    if item.spec.purpose == "review" || item.role == "review" {
        title.push_str(&format!(" · {}", tr_ref(language, "Review")));
    }
    if let Some(agent) = item.agent.as_ref().filter(|a| !a.agent.is_empty()) {
        title = format!(
            "{title} · {}",
            agent_label(
                s,
                &agent.agent,
                agent.model.as_deref(),
                agent.variant.as_deref()
            )
        );
    }
    let sub = run.subtasks.iter().find(|sub| sub.task_id == item.task_id);
    let task_title = sub.map(|sub| sub.title.as_str()).unwrap_or(&item.title);
    if item.role != "lead" && !task_title.trim().is_empty() {
        title = format!("{title} · {}", label(task_title, SHORT));
    }
    let machine_badge = item
        .machine
        .as_deref()
        .or_else(|| item.agent.as_ref().and_then(|a| a.machine.as_deref()))
        .or_else(|| sub.and_then(|sub| sub.machine.as_deref()))
        .map(str::trim)
        .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("self"))
        .map(|m| label(&s.computer_short_name(m), SHORT));
    let detailed = details_expanded(s, run);

    // A settled item shows the task's end state, which may be a failure.
    let status = match item.status.kind.as_str() {
        "settled" => item
            .status
            .state
            .as_deref()
            .filter(|st| !st.is_empty())
            .or(Some(item.state.as_str()).filter(|st| !st.is_empty()))
            .unwrap_or("settled"),
        "" => item.state.as_str(),
        kind => kind,
    };
    let mut facts = vec![match (status, &item.status.reason) {
        ("failed", Some(reason)) if !reason.is_empty() => {
            format!("{}: {}", word(language, status), label(reason, LONG))
        }
        _ => word(language, status),
    }];
    let has_verdict = if let Some(verdict) = item.result.as_ref().and_then(|r| r.review.as_ref()) {
        facts.push(format!(
            "{} · {}",
            word(language, &verdict.outcome),
            label(&verdict.summary, LONG)
        ));
        true
    } else {
        false
    };
    if item.attempt > 1 {
        facts.push(format!("{} {}", tr_ref(language, "Attempt"), item.attempt));
    }
    if let Some(c) = item.changes.as_ref().filter(|c| c.files > 0) {
        facts.push(format!(
            "{} {} +{} −{}",
            c.files,
            tr_ref(language, "files"),
            c.additions,
            c.deletions
        ));
    }
    // The gateway's own verify runs for this item; the last one counts.
    if let Some(run) = v2
        .gates
        .runs
        .iter()
        .rev()
        .find(|r| !item.task_id.is_empty() && r.item.as_deref() == Some(item.task_id.as_str()))
    {
        let command = label(&run.command, SHORT);
        facts.push(match run.exit_code {
            Some(0) => format!("{}: {command}", tr_ref(language, "Passed")),
            Some(code) => format!("{} {} ({code})", tr_ref(language, "Verify failed"), command),
            None => format!("{} {command}", tr_ref(language, "Verification")),
        });
    }

    let live_progress = item
        .progress
        .as_deref()
        .or_else(|| sub.and_then(|sub| sub.progress.as_deref()))
        .map(|line| label(line, LONG))
        .filter(|line| !line.is_empty());
    let settled_summary = item
        .summary
        .as_deref()
        .or_else(|| sub.and_then(|sub| sub.summary.as_deref()))
        .map(|line| label(line, LONG))
        .filter(|line| !line.is_empty());
    let activity_detail = match status {
        "running" | "working" | "dispatching" | "held" => live_progress,
        "waiting" | "idle_unconfirmed" | "done" | "settled" if !has_verdict => {
            live_progress.or(settled_summary)
        }
        "failed" if item.status.reason.as_deref().unwrap_or("").is_empty() => settled_summary,
        _ => None,
    };

    let title_row = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .children(machine_badge.map(|comp| {
            el().px(5.0)
                .py(1.0)
                .radius(k.radius.sm)
                .fill(k.c.text_base.alpha(0.08))
                .child(
                    text(comp)
                        .font(k.ty.caption())
                        .color(k.c.text_muted)
                        .single_line(),
                )
        }))
        .child(
            text(title)
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .single_line()
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );

    let mut lines = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(title_row)
        .child(
            text(facts.join(" · "))
                .font(k.ty.caption())
                .color(k.c.text_muted)
                .single_line()
                .truncate(),
        )
        .children(activity_detail.map(|line| {
            text(line)
                .font(k.ty.caption())
                .color(k.c.text_faint)
                .single_line()
                .truncate()
        }));

    // Takeover history: when there was more than one attempt, every attempt
    // with its agent and how it ended (the live one reads "Current").
    if detailed && item.attempts.len() > 1 {
        for a in item.attempts.iter().take(ROWS_PER_ITEM) {
            let who = a
                .agent
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| agent_label(s, id, a.model.as_deref(), None))
                .unwrap_or_default();
            let end = a
                .end_reason
                .as_deref()
                .map(|r| word(language, r))
                .unwrap_or_else(|| {
                    tr(
                        language,
                        if a.ended_ms.is_some() {
                            "Ended"
                        } else {
                            "Current"
                        },
                    )
                });
            lines = lines.child(
                text(format!("#{} {who} · {end}", a.n))
                    .font(k.ty.caption())
                    .color(k.c.text_faint)
                    .single_line()
                    .truncate(),
            );
        }
        let more = hidden(item.attempts.len(), ROWS_PER_ITEM, item.attempts_truncated);
        if more > 0 {
            lines = lines.child(more_not_shown(k, more, language));
        }
    }
    if let Some(wt) = item
        .worktree
        .as_ref()
        .filter(|w| detailed && !w.branch.is_empty())
    {
        let merge = item
            .merge
            .as_ref()
            .filter(|m| !m.kind.is_empty())
            .map(|m| format!(" · {}", word(language, &m.kind)))
            .unwrap_or_default();
        lines = lines.child(caption(
            k,
            format!(
                "{} {}{merge}",
                tr_ref(language, "Work directory"),
                label(&wt.branch, SHORT)
            ),
        ));
    }
    if let Some(m) = item
        .merge
        .as_ref()
        .filter(|m| detailed && !m.files.is_empty())
    {
        let color = if m.kind == "conflict" {
            k.c.danger.fg
        } else {
            k.c.text_muted
        };
        for f in m.files.iter().take(ROWS_PER_ITEM) {
            lines = lines.child(
                text(label(f, SHORT))
                    .font(k.ty.mono)
                    .color(color)
                    .single_line()
                    .truncate(),
            );
        }
        let more = hidden(m.files.len(), ROWS_PER_ITEM, m.files_truncated);
        if more > 0 {
            lines = lines.child(more_not_shown(k, more, language));
        }
    }

    let mark = item
        .agent
        .as_ref()
        .filter(|a| !a.agent.is_empty())
        .map(|a| agents::mark(&a.agent, 12.0, s.dark));
    let mut item_row = row()
        .key(format!("mao-item-{idx}"))
        .w_full()
        .px(10.0)
        .py(7.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.surface_weak)
        .child(
            el().size(6.0, 6.0)
                .mt(5.0)
                .radius(3.0)
                .fill(status_color(k, status)),
        )
        .children(mark)
        .child(lines);
    if let Some((computer, target)) = openable_session(s, run, item.asid.as_deref()) {
        let parent = (!run.coder_asid.is_empty()
            && !run.coder_asid.starts_with("new-")
            && run.coder_asid != target)
            .then(|| run.coder_asid.clone());
        let agent = item.agent.as_ref().map(|a| a.agent.clone());
        item_row = item_row.on_press(move |s: &mut UiState| {
            // The detail sheet shows the current computer's sessions only;
            // a run elsewhere opens on its own computer.
            if s.current_computer() != computer {
                s.open_session_on(&computer, &target);
                return;
            }
            s.remember_subagent_context_with_agent(&target, parent.as_deref(), agent.as_deref());
            match &parent {
                Some(p) => s.open_detail(p, &target),
                None => s.open_session_on(&computer, &target),
            }
        });
    }
    item_row
}

fn gates_block(s: &UiState, k: &Kit, gates: &MaoGates, language: Language) -> El {
    let mut verification = col().w_full().gap(2.0);
    // Older runs were cut first, so these are the newest final-gate runs.
    for run in gates.runs.iter().filter(|r| r.item.is_none()) {
        let exit = run
            .exit_code
            .map(|code| format!(" · {} {code}", tr_ref(language, "exit")))
            .unwrap_or_default();
        verification = verification.child(
            text(format!("{}{exit}", label(&run.command, SHORT)))
                .font(k.ty.mono)
                .color(if run.exit_code.is_some_and(|c| c != 0) {
                    k.c.danger.fg
                } else {
                    k.c.text_muted
                })
                .single_line()
                .truncate(),
        );
    }
    if gates.runs_truncated > 0 {
        verification = verification.child(more_not_shown(k, gates.runs_truncated, language));
    }

    let mut review = col().w_full().gap(2.0);
    if let Some(r) = gates.reviewer.as_ref().filter(|r| !r.agent.is_empty()) {
        review = review.child(caption(
            k,
            format!(
                "{} {}",
                tr_ref(language, "Reviewer"),
                agent_label(s, &r.agent, r.model.as_deref(), r.variant.as_deref())
            ),
        ));
    }
    if let Some(v) = &gates.verdict {
        if !v.summary.trim().is_empty() {
            review = review.child(caption(k, label(&v.summary, LONG)));
        }
        for issue in &v.issues {
            let place = match (&issue.file, issue.line) {
                (Some(f), Some(l)) => format!(" · {}:{l}", label(f, SHORT)),
                (Some(f), None) => format!(" · {}", label(f, SHORT)),
                _ => String::new(),
            };
            review = review.child(
                text(format!(
                    "{}{place} · {}",
                    severity_word(language, &issue.severity),
                    label(&issue.note, LONG)
                ))
                .font(k.ty.caption())
                .color(if matches!(issue.severity.as_str(), "critical" | "high") {
                    k.c.danger.fg
                } else {
                    k.c.text_muted
                })
                .wrap()
                .w_full(),
            );
        }
        if v.issues_truncated > 0 {
            review = review.child(more_not_shown(k, v.issues_truncated, language));
        }
    }

    col().w_full().gap(8.0).child(verification).child(review)
}
