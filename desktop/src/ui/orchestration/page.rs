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
    let selected = s
        .orchestration
        .selected_run
        .as_deref()
        .and_then(|id| s.orchestration.runs.iter().find(|r| r.id == id))
        .filter(|sel| {
            groups
                .iter()
                .any(|(latest, _)| latest.session_group_key() == sel.session_group_key())
        })
        .or_else(|| groups.first().map(|(latest, _)| *latest));
    let selected_group_key = selected.map(|r| r.session_group_key());

    let mut body = row().key("mao-body").w_full().grow(1.0).min_h(0.0);
    if s.orchestration.runs.is_empty() {
        body = body.child(page_empty(s, k));
    } else {
        body = body
            .child(page_list(s, k, &groups, selected_group_key))
            .child(
                el().key("mao-rule")
                    .w(1.0)
                    .h_full()
                    .fill(k.c.border_weak)
                    .a11y_hidden(),
            )
            .child(match selected {
                Some(run) => page_detail(s, k, run),
                None => col()
                    .key("mao-detail-empty")
                    .w(0.0)
                    .grow(0.64)
                    .min_w(0.0)
                    .h_full()
                    .center()
                    .child(
                        text(tr_ref(language, "No matching Shepherd run"))
                            .font(k.ty.small)
                            .color(k.c.text_faint),
                    ),
            });
    }

    let page = col()
        .key("mao")
        .max_w(MAX_W)
        .h_full()
        .min_h(0.0)
        .child(page_head(s, k, layer, stacked))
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

fn page_head(s: &UiState, k: &Kit, layer: &mut Vec<El>, stacked: bool) -> El {
    let language = s.cfg.general.language;
    let coder_id = s.start_agent.clone();
    let reviewer = effective_reviewer(s, &coder_id);
    let max_rounds = s.cfg.ui.mao.max_rounds.clamp(1, 5);
    let reviewer_menu = reviewer_config_menu(
        s,
        k,
        layer,
        MaoMenuAnchor::Page,
        &coder_id,
        &reviewer,
        max_rounds,
        Placement::BottomEnd,
    );

    let mut controls = row().gap(8.0).center_y().flex_wrap();
    if s.cfg.ui.mao.auto_review {
        controls = controls.child(reviewer_menu);
    }
    controls = controls.child(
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
                    row()
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .flex_wrap()
                        .child(
                            text(tr_ref(language, "Collaborate"))
                                .key("page-title")
                                .font(TextStyle {
                                    size: 20.0,
                                    line_height: 26.0,
                                    ..k.ty.ui_medium
                                })
                                .color(k.c.text_base),
                        )
                        .child(Badge::new("Shepherd").variant(BadgeVariant::Subtle).build(k)),
                )
                .child(
                    text(tr_ref(
                        language,
                        "Set a goal once. Agents execute, review independently, and switch automatically if quotas run out.",
                    ))
                    .key("page-subtitle")
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .wrap()
                    .w_full(),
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
                k.c.layer_02.alpha(0.85)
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
    let steps = [
        (
            "1",
            tr_ref(language, "Describe your goal once"),
            tr_ref(
                language,
                "Works for coding, writing, research, or planning. The lead agent works autonomously and delegates subtasks only when helpful.",
            ),
        ),
        (
            "2",
            tr_ref(language, "Independent review loop"),
            tr_ref(
                language,
                "A second agent reviews the output, surfaces high-priority issues clearly, and iterates with you until ready.",
            ),
        ),
        (
            "3",
            tr_ref(language, "Smart pool & quota failover"),
            tr_ref(
                language,
                "Routes across your configured agent pool automatically and switches seamlessly when a model hits its quota limit.",
            ),
        ),
    ];

    let mut cards = row().gap(12.0).flex_wrap().w_full().max_w(860.0);
    for (num, title, desc) in steps {
        cards = cards.child(
            col()
                .grow(1.0)
                .min_w(230.0)
                .max_w(280.0)
                .padding(18.0)
                .gap(10.0)
                .radius(k.radius.lg)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_weak)
                .child(
                    row()
                        .w_full()
                        .gap(10.0)
                        .center_y()
                        .child(
                            el().size(24.0, 24.0)
                                .radius(12.0)
                                .fill(k.c.bg_accent.alpha(0.16))
                                .border(1.0, k.c.bg_accent.alpha(0.45))
                                .center()
                                .child(text(num).font(k.ty.small_medium).color(k.c.text_accent)),
                        )
                        .child(
                            text(title)
                                .font(k.ty.ui_medium)
                                .color(k.c.text_base)
                                .wrap()
                                .grow(1.0)
                                .min_w(0.0),
                        ),
                )
                .child(
                    text(desc)
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .wrap()
                        .w_full(),
                ),
        );
    }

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
        .child(cards)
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

fn page_list(
    s: &UiState,
    k: &Kit,
    groups: &[(&MaoRun, usize)],
    selected_group_key: Option<&str>,
) -> El {
    let language = s.cfg.general.language;
    let now = now_ms();
    let mut rows = col().key("mao-rows").w_full().padding(14.0).gap(6.0);
    for &(run, turn_count) in groups {
        let is_selected = selected_group_key == Some(run.session_group_key());
        let id = run.id.clone();
        let session_title = session_display_title(s, run);
        let lead_name = s.agent_name(&run.coder.agent);
        let accent = phase_color(k, &run.phase);
        let visible_files = run.workspace_files();
        let (adds, dels) = diff_totals(&visible_files);
        let high_count = run.findings.iter().filter(|f| f.severity == "high").count();

        let header = row()
            .w_full()
            .gap(8.0)
            .center_y()
            .child(el().size(7.0, 7.0).radius(3.5).fill(accent))
            .child(
                text(session_title)
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(phase_badge_for_run(k, run, language));

        let status_summary = if high_count > 0 && run.needs_attention() {
            format!("{high_count} {}", tr_ref(language, "high priority"))
        } else if run.is_active() {
            let live = inspect_agent_live(
                s,
                k,
                Some(run.coder_asid.as_str()),
                matches!(run.phase, MaoPhase::Coding { .. }),
                language,
            );
            if !run.subtasks.is_empty() {
                let done = run
                    .subtasks
                    .iter()
                    .filter(|t| matches!(t.state.as_str(), "done" | "idle_unconfirmed"))
                    .count();
                format!(
                    "{lead_name} · {} {done}/{}",
                    tr_ref(language, "Subtasks"),
                    run.subtasks.len()
                )
            } else {
                format!("{lead_name} · {}", live.activity_line)
            }
        } else if !visible_files.is_empty() {
            format!(
                "{} {} · +{adds} -{dels}",
                visible_files.len(),
                tr_ref(language, "files")
            )
        } else if let MaoPhase::Failed { error } = &run.phase {
            humanize_failure_reason(run, error, language)
        } else {
            concise_excerpt(&run.goal, 82)
        };

        let status_line = text(clean_one_line(&status_summary))
            .font(k.ty.small)
            .color(if high_count > 0 && run.needs_attention() {
                k.c.danger.fg
            } else if matches!(run.phase, MaoPhase::ChangesRequested { .. }) {
                k.c.warning.fg
            } else {
                k.c.text_muted
            })
            .single_line()
            .truncate()
            .w_full();

        let mut meta_parts = Vec::with_capacity(3);
        if !run.computer.trim().is_empty() {
            meta_parts.push(s.computer_short_name(&run.computer));
        }
        if let Some(dir) = std::path::Path::new(&run.cwd)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
        {
            meta_parts.push(dir);
        }
        if turn_count > 1 {
            meta_parts.push(format!("{turn_count} {}", tr_ref(language, "turns")));
        }
        let meta = row()
            .w_full()
            .gap(6.0)
            .center_y()
            .child(agents::mark(&run.coder.agent, 11.0, s.dark))
            .child(
                text(meta_parts.join(" · "))
                    .font(k.ty.caption())
                    .color(k.c.text_faint)
                    .single_line()
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(
                text(ago(run.updated_ms, now, language))
                    .font(k.ty.caption())
                    .color(k.c.text_faint),
            );

        let [c0, c1, _] = crate::theme::look::highlight_colors_for(k, k.dark);
        let mut row_card = col()
            .key(format!("mao-row-{}", run.session_group_key()))
            .w_full()
            .px(12.0)
            .py(11.0)
            .gap(5.0)
            .radius(k.radius.lg)
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut UiState| {
                s.orchestration.selected_run = Some(id.clone());
                s.orchestration.finding_severity_filter = None;
            })
            .child(header)
            .child(status_line)
            .child(meta);
        if is_selected {
            row_card = row_card.linear_gradient(
                std::f32::consts::FRAC_PI_2,
                [(0.0, c0.alpha(0.18)), (1.0, c1.alpha(0.10))],
            );
        } else {
            row_card = row_card.fill(k.c.layer_01.alpha(0.52));
        }
        rows = rows.child(row_card);
    }
    col()
        .key("mao-list")
        .w(0.0)
        .grow(0.35)
        .min_w(260.0)
        .h_full()
        .min_h(0.0)
        .child(
            col()
                .key("mao-list-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(rows)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_bar(k),
        )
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
