//! Dashboard page (Mode::Mao).

use super::*;

// ---- Dashboard Page (Mode::Mao) -----------------------------------------------------------

pub fn page_view(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let language = s.cfg.general.language;
    let card_w = rune::memo::layout_with("main", |r| r[2])
        .unwrap_or(1080.0)
        .min(MAX_W);
    let stacked = card_w < STACK_AT;

    // Session-centric grouping: 1 row per primary orchestrated session (`coder_asid`),
    // rather than creating a separate list row for every chat message.
    let groups = s.orchestration.grouped_sessions(s.orchestration.filter);
    let body = if s.orchestration.show_global_pools {
        col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(settings_card(s, k, layer))
            .scroll(rune::ScrollSpec {
                stick_bottom: false,
            })
            .scroll_bar(k)
    } else if s.orchestration.runs.is_empty() {
        page_empty(s, k)
    } else if groups.is_empty() {
        col().w_full().grow(1.0).center().child(
            text(tr_ref(language, "No matching Shepherd run"))
                .font(k.ty.small)
                .color(k.c.text_muted),
        )
    } else {
        page_list(s, k, &groups, layer)
    };

    let page = col()
        .key("mao")
        .max_w(1120.0)
        .h_full()
        .min_h(0.0)
        .child(page_head(s, k, stacked))
        .children((!s.orchestration.runs.is_empty()).then(|| page_filters(s, k)))
        .child(body);

    row()
        .key("mao-centre")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(el().grow(1.0))
        .child(page.w_full())
        .child(el().grow(1.0))
}

fn page_head(s: &UiState, k: &Kit, stacked: bool) -> El {
    let language = s.cfg.general.language;
    let controls = row()
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(
            icons::header_button(&icons::SETTINGS, tr_ref(language, "Global model defaults"))
                .on_press(|s: &mut UiState| {
                    s.orchestration.show_global_pools = !s.orchestration.show_global_pools;
                    s.orchestration.pool_editor = None;
                    s.menu = None;
                })
                .build(k)
                .key("mao-global-pools"),
        )
        .child(
            Button::new(tr_ref(language, "New task"))
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut UiState| {
                    if !s.cfg.ui.mao.enabled {
                        toggle_enabled(s, Slot::Start);
                    }
                    s.go(Mode::Home);
                })
                .build(k)
                .key("mao-page-new"),
        );

    let line = if stacked { col() } else { row().center_y() };
    line.key("mao-head")
        .w_full()
        .px(24.0)
        .pt(20.0)
        .pb(10.0)
        .gap(if stacked { 10.0 } else { 18.0 })
        .child(
            col()
                .key("mao-title")
                .grow(if stacked { 0.0 } else { 1.0 })
                .shrink()
                .min_w(0.0)
                .gap(3.0)
                .child(
                    text(tr_ref(language, "Overview"))
                        .key("page-title")
                        .font(TextStyle {
                            size: 20.0,
                            line_height: 26.0,
                            ..k.ty.ui_medium
                        })
                        .color(k.c.text_base),
                ),
        )
        .child(controls)
}

fn page_filters(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;
    let mut pills = row()
        .key("mao-state-filter")
        .gap(6.0)
        .center_y()
        .flex_wrap();
    for f in Filter::ALL {
        let count = s.orchestration.grouped_sessions(f).len();
        let selected = s.orchestration.filter == f;
        let attention = f == Filter::Review && count > 0;
        let fill = if selected {
            if attention {
                k.c.warning.icon.alpha(0.18)
            } else {
                k.c.text_base.alpha(0.10)
            }
        } else if attention {
            k.c.warning.icon.alpha(0.10)
        } else {
            k.c.layer_01.alpha(0.45)
        };
        let ink = if selected {
            if attention {
                k.c.warning.fg
            } else {
                k.c.text_base
            }
        } else if attention {
            k.c.warning.fg
        } else {
            k.c.text_muted
        };
        let mut pill = row()
            .key(format!("mao-filter-{f:?}"))
            .h(28.0)
            .px(10.0)
            .gap(6.0)
            .center_y()
            .radius(k.radius.lg)
            .fill(fill)
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut UiState| {
                s.orchestration.filter = f;
            })
            .child(
                text(f.word(language))
                    .font(if selected {
                        k.ty.small_medium
                    } else {
                        k.ty.small
                    })
                    .color(ink)
                    .single_line(),
            );
        if count > 0 && f != Filter::All {
            pill = pill.child(
                el().h(16.0)
                    .px(5.0)
                    .radius(k.radius.sm)
                    .center()
                    .fill(if attention {
                        k.c.warning.icon.alpha(0.22)
                    } else {
                        k.c.text_base.alpha(0.08)
                    })
                    .child(
                        text(count.to_string())
                            .font(k.ty.caption())
                            .color(if attention {
                                k.c.warning.fg
                            } else {
                                k.c.text_faint
                            }),
                    ),
            );
        }
        pills = pills.child(pill);
    }

    row()
        .key("mao-filters")
        .w_full()
        .px(24.0)
        .pb(10.0)
        .center_y()
        .gap(10.0)
        .child(pills)
        .child(el().grow(1.0))
        .child(
            Button::new(tr_ref(language, "Refresh"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(request_gateway_sync)
                .build(k)
                .key("mao-page-sync"),
        )
}

pub(super) fn page_empty(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;

    col()
        .key("mao-empty")
        .w_full()
        .h_full()
        .center()
        .padding(28.0)
        .gap(18.0)
        .child(
            el().size(52.0, 52.0)
                .radius(k.radius.xl)
                .fill(k.c.bg_accent.alpha(0.12))
                .border(1.0, k.c.bg_accent.alpha(0.35))
                .center()
                .child(icon(&glyphs::WORKFLOW, 26.0).color(k.c.text_accent)),
        )
        .child(
            text(tr_ref(language, "No collaboration runs yet"))
                .font(k.ty.ui_medium)
                .color(k.c.text_base),
        )
        .child(
            Button::new(tr_ref(language, "Start collaborating"))
                .variant(ButtonVariant::Submit)
                .on_press(|s: &mut UiState| {
                    if !s.cfg.ui.mao.enabled {
                        toggle_enabled(s, Slot::Start);
                    }
                    s.go(Mode::Home);
                })
                .build(k)
                .key("mao-empty-cta"),
        )
}

/// Count reported work separately from unconfirmed stops. Cancelled attempts
/// and the Lead are not deliverables and must not inflate progress.
#[derive(Debug, Default, PartialEq, Eq)]
struct Progress {
    done: usize,
    total: usize,
    unconfirmed: usize,
}

fn progress(run: &MaoRun) -> Progress {
    let states: Vec<&str> = if run.v2.items.is_empty() {
        run.subtasks
            .iter()
            .map(|task| task.state.as_str())
            .collect()
    } else {
        run.v2
            .items
            .iter()
            .filter(|item| item.role != "lead")
            .map(|item| item.state.as_str())
            .collect()
    };
    let mut progress = Progress::default();
    for state in states {
        if matches!(state, "cancelled" | "skipped") {
            continue;
        }
        progress.total += 1;
        progress.done += usize::from(state == "done");
        progress.unconfirmed += usize::from(state == "idle_unconfirmed");
    }
    progress
}

/// Prefer the actual question/failure over a generic phase label. A Bot's
/// question to its Lead is a blocker, not automatically a question to the user.
fn reason(run: &MaoRun, language: Language) -> String {
    let target = run
        .attention
        .as_ref()
        .and_then(|a| a.params.item.as_deref());
    if let Some(item) = target.and_then(|id| run.v2.items.iter().find(|i| i.task_id == id)) {
        if let Some(reason) = item
            .result
            .as_ref()
            .and_then(|r| r.question.as_deref())
            .filter(|q| !q.trim().is_empty())
            .or_else(|| {
                item.status
                    .reason
                    .as_deref()
                    .filter(|r| !r.trim().is_empty())
            })
        {
            return format!("{}: {}", item.title, clean_one_line(reason));
        }
    }
    match shown(run, language) {
        Shown::Text(line) => {
            let title = run
                .attention
                .as_ref()
                .and_then(|a| a.params.title.as_deref());
            match title.filter(|title| !title.is_empty() && !line.contains(title)) {
                Some(title) => format!("{title}: {line}"),
                None => line,
            }
        }
        Shown::Phase(MaoPhase::Failed { error }) => humanize_failure_reason(run, &error, language),
        Shown::Phase(MaoPhase::ChangesRequested { feedback, .. }) => run
            .findings
            .iter()
            .find(|f| f.severity == "high")
            .or_else(|| run.findings.first())
            .map(|f| f.message.clone())
            .filter(|note| !note.trim().is_empty())
            .unwrap_or_else(|| {
                if feedback.trim().is_empty() {
                    tr(language, "Changes requested")
                } else {
                    clean_one_line(&feedback)
                }
            }),
        _ => String::new(),
    }
}

fn page_list(s: &UiState, k: &Kit, groups: &[(&MaoRun, usize)], layer: &mut Vec<El>) -> El {
    let language = s.cfg.general.language;
    let now = now_ms();
    let mut rows = col().key("mao-rows").w_full().padding(24.0).gap(12.0);
    for &(run, _) in groups {
        let id = run.id.clone();
        let needs_you = run.needs_attention();
        let progress = progress(run);
        let state = run.attention.as_ref().map(|a| a.state.as_str());
        let status = if needs_you {
            "Needs you"
        } else {
            match state {
                Some("paused") => "Paused",
                Some("waiting_quota") => "Waiting for quota",
                Some("done") => "Completed",
                Some("cancelled") => "Cancelled",
                _ => match run.phase {
                    MaoPhase::Approved { .. } => "Completed",
                    MaoPhase::Cancelled => "Cancelled",
                    MaoPhase::Reviewing { .. } => "Review",
                    _ => "Working",
                },
            }
        };
        let mut card = col()
            .key(format!("mao-row-{}", run.session_group_key()))
            .w_full()
            .padding(16.0)
            .gap(8.0)
            .radius(k.radius.lg)
            .fill(k.c.layer_01.alpha(0.52))
            .border(
                1.0,
                if needs_you {
                    k.c.warning.icon.alpha(0.5)
                } else {
                    k.c.border_weak
                },
            )
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut UiState| open_run_inspector(s, &id))
            .child(
                row()
                    .w_full()
                    .gap(12.0)
                    .center_y()
                    .child(
                        text(concise_excerpt(&session_display_title(s, run), 120))
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base)
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .child(
                        Badge::new(tr_ref(language, status))
                            .variant(if needs_you {
                                BadgeVariant::Warning
                            } else {
                                BadgeVariant::Subtle
                            })
                            .build(k),
                    )
                    .child(run_settings::button(s, k, run)),
            );
        if progress.total > 0 {
            let mut line = tr(language, "Tasks completed: {done}/{total}")
                .replace("{done}", &progress.done.to_string())
                .replace("{total}", &progress.total.to_string());
            if progress.unconfirmed > 0 {
                line.push_str(&format!(
                    " · {} {}",
                    progress.unconfirmed,
                    tr_ref(language, "Awaiting confirmation")
                ));
            }
            card = card.child(text(line).font(k.ty.small).color(k.c.text_muted).wrap());
        }
        let reason = concise_excerpt(&reason(run, language), 280);
        if !reason.is_empty() {
            let line = reason;
            card = card.child(
                text(line)
                    .font(k.ty.small)
                    .color(if needs_you {
                        k.c.warning.fg
                    } else {
                        k.c.text_muted
                    })
                    .wrap()
                    .w_full(),
            );
        }
        // Only surface gates that have actually run; pending gates add no information.
        let gates = &run.v2.gates;
        let mut checks = row().gap(12.0).center_y().flex_wrap();
        for (label, status) in [
            ("Verification", gates.verification.as_str()),
            ("Review", gates.review.as_str()),
        ] {
            if !matches!(status, "" | "pending") {
                checks = checks.child(items_view::gate_chip(
                    k,
                    tr_ref(language, label),
                    status,
                    language,
                ));
            }
        }
        if gates.verification != "pending" || gates.review != "pending" {
            card = card.child(checks);
        }
        let folder = std::path::Path::new(&run.cwd)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        card = card.child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    text(format!(
                        "{} · {folder}",
                        s.computer_short_name(&run.computer)
                    ))
                    .font(k.ty.caption())
                    .color(k.c.text_faint)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
                )
                .child(
                    text(ago(run.updated_ms, now, language))
                        .font(k.ty.caption())
                        .color(k.c.text_faint),
                ),
        );
        rows = rows.child(card);
        if s.orchestration
            .pool_editor
            .as_ref()
            .is_some_and(|editor| editor.run == run.id)
        {
            rows = rows.children(run_settings::panel(s, k, layer));
        }
    }
    col()
        .key("mao-list-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(rows)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .scroll_bar(k)
}

pub(super) struct FileDirGroup<'a> {
    pub(super) dir: String,
    pub(super) files: Vec<&'a MaoDeliverableFile>,
    pub(super) additions: usize,
    pub(super) deletions: usize,
}

pub(super) fn group_files_by_dir(files: &[MaoDeliverableFile]) -> Vec<FileDirGroup<'_>> {
    let mut order: Vec<String> = Vec::new();
    let mut by_dir: HashMap<String, Vec<&MaoDeliverableFile>> = HashMap::new();
    for file in files {
        let dir = file
            .path
            .rsplit_once('/')
            .map(|(d, _)| format!("{d}/"))
            .unwrap_or_default();
        if !by_dir.contains_key(&dir) {
            order.push(dir.clone());
        }
        by_dir.entry(dir).or_default().push(file);
    }
    order
        .into_iter()
        .filter_map(|dir| {
            let group_files = by_dir.remove(&dir)?;
            let (additions, deletions) = group_files.iter().fold((0usize, 0usize), |(a, d), f| {
                (a.saturating_add(f.additions), d.saturating_add(f.deletions))
            });
            Some(FileDirGroup {
                dir,
                files: group_files,
                additions,
                deletions,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_excludes_cancelled_attempts_and_requires_confirmed_completion() {
        let mut run = MaoRun::default();
        run.v2.items = [
            ("lead", "done"),
            ("bot", "done"),
            ("bot", "idle_unconfirmed"),
            ("review", "cancelled"),
            ("bot", "skipped"),
            ("bot", "running"),
        ]
        .into_iter()
        .map(|(role, state)| MaoItem {
            role: role.into(),
            state: state.into(),
            ..Default::default()
        })
        .collect();
        assert_eq!(
            progress(&run),
            Progress {
                done: 1,
                total: 3,
                unconfirmed: 1
            }
        );
    }

    #[test]
    fn attention_overrides_running_phase_and_surfaces_the_target_question() {
        let mut run = MaoRun {
            attention: Some(MaoAttention {
                state: "needs_you".into(),
                code: "waiting_answer".into(),
                params: MaoAttentionParams {
                    item: Some("deploy".into()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        run.v2.items.push(MaoItem {
            task_id: "deploy".into(),
            title: "Deploy".into(),
            result: Some(MaoWorkResult {
                question: Some("Which environment?".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert!(Filter::Review.keeps(&run));
        assert!(!Filter::Active.keeps(&run));
        assert_eq!(reason(&run, Language::En), "Deploy: Which environment?");
        run.attention.as_mut().unwrap().state = "working".into();
        run.phase = MaoPhase::ChangesRequested {
            round: 1,
            feedback: String::new(),
        };
        assert!(!Filter::Review.keeps(&run));
        assert!(Filter::Active.keeps(&run));
        run.attention.as_mut().unwrap().state = "failed".into();
        assert!(Filter::Review.keeps(&run));
        run.phase = MaoPhase::Cancelled;
        assert!(!Filter::Done.keeps(&run));
        run.phase = MaoPhase::Approved {
            round: 1,
            summary: String::new(),
        };
        assert!(Filter::Done.keeps(&run));
    }
}
