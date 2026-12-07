//! A run of tool calls between two messages, folded: one line showing the
//! newest call as it happens (a spinner while it runs), how many calls the
//! run holds and what they came to (+/- lines, failures, time). It opens to
//! the calls' own rows. Folded, it still shows what needs the owner: a call
//! waiting for approval and pictures stay in view, failures are a badge
//! that opens the group at the first one.

use muqun_gateway::agents::{AgentPart, TimelineItem};
use rune::{col, icon, row, text, Cursor, El, Icon};

use super::{glyphs, CardState, Tcx};
use crate::model::activity::{self, Summary};
use crate::model::tool_view as tv;
use crate::ui::UiState;

/// `n` of a thing: `6 files`.
fn count(cx: &Tcx, n: usize, en_one: &'static str, en_many: &'static str) -> String {
    if n == 1 {
        format!("1 {}", cx.t(en_one))
    } else {
        format!("{n} {}", cx.t(en_many))
    }
}

/// The summary's phrases, in the order a reader scans for them (the line's
/// tooltip).
pub fn phrases(cx: &Tcx, s: &Summary) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |n: usize, verb: &'static str, noun: String| {
        if n > 0 {
            out.push(format!("{} {noun}", cx.t(verb)));
        }
    };
    push(s.read, "Read", count(cx, s.read, "file", "files"));
    push(s.edited, "edited", count(cx, s.edited, "file", "files"));
    push(s.ran, "ran", count(cx, s.ran, "command", "commands"));
    push(
        s.searched,
        "searched",
        count(cx, s.searched, "time", "times"),
    );
    push(s.web, "browsed", count(cx, s.web, "page", "pages"));
    push(
        s.subagents,
        "started",
        count(cx, s.subagents, "subagent", "subagents"),
    );
    push(s.other, "used", count(cx, s.other, "tool", "tools"));
    // Sentence case: the line starts with a capital whatever comes first.
    if let Some(first) = out.first_mut() {
        let mut chars = first.chars();
        if let Some(c) = chars.next() {
            *first = c.to_uppercase().chain(chars).collect();
        }
    }
    out
}

/// The newest row as the folded line names it: glyph, verb and target.
fn latest(cx: &Tcx, item: &TimelineItem) -> (&'static Icon, String, String) {
    match &item.part {
        AgentPart::Tool(call) => {
            let kind = activity::tool_kind(call);
            let rec = tv::input_record(call);
            let mut target = tv::target(kind, rec.as_ref());
            if kind == tv::ToolKind::Shell {
                target = tv::display_command(&target);
            } else if target.starts_with('/') || target.starts_with("~/") {
                target = tv::basename(&target).to_string();
            }
            if target.is_empty() {
                target = call.title.clone().unwrap_or_default();
            }
            let verb = super::tool::verb_of(cx, kind, call);
            (
                super::tool::glyph(kind),
                verb,
                tv::first_line(&target).to_string(),
            )
        }
        AgentPart::Shell { command, .. } => (
            &glyphs::TERMINAL,
            cx.t("Run").to_string(),
            tv::first_line(command).to_string(),
        ),
        AgentPart::Diff { file, .. } => (
            &glyphs::EDIT_FILE,
            cx.t("Changed").to_string(),
            tv::basename(file).to_string(),
        ),
        AgentPart::Todo { .. } => (&glyphs::TASK_LIST, cx.t("Tasks").to_string(), String::new()),
        AgentPart::Reasoning { text, .. } => (
            &glyphs::REASONING,
            cx.t("Thought").to_string(),
            tv::first_line(text.trim().trim_start_matches('*')).to_string(),
        ),
        _ => (&glyphs::TOOL, cx.t("Working").to_string(), String::new()),
    }
}

fn seconds(ms: u64) -> String {
    if ms < 60_000 {
        format!("{:.0} s", ms as f32 / 1000.0)
    } else {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// The only row of a group holding one, which draws as that plain row.
pub fn lone<'a>(cx: &Tcx<'a>, start: usize, end: usize) -> Option<&'a TimelineItem> {
    let tl = cx.tl()?;
    if tl.folds(start, end) {
        return None;
    }
    tl.items[start..end]
        .iter()
        .find(|i| activity::class(i) == activity::Class::Activity)
}

/// The calls under a hairline rail, as the list draws them.
fn rail(cx: &Tcx, key: &'static str, rows: Vec<El>) -> El {
    let k = cx.k;
    let mut list = col().key(key).w_full().gap(4.0).grow(1.0).shrink();
    for r in rows {
        list = list.child(r);
    }
    let rail = row()
        .key(format!("rail-{key}"))
        .w_full()
        .child(
            col()
                .key("line")
                .w(1.0)
                .h_full()
                .ml(11.0)
                .mr(6.0)
                .fill(k.c.bg_accent.alpha(0.25)),
        )
        .child(list);
    if cx.reduced_motion() {
        rail
    } else {
        rail.transition(rune::Transition::opacity())
    }
}

pub fn view(cx: &Tcx, key: &str, start: usize, end: usize) -> El {
    let k = cx.k;
    let Some(tl) = cx.tl() else {
        return col();
    };
    let items = &tl.items[start..end];
    let summary = tl.group_stats(key, start, end);
    let open = cx.is_open(key, false);
    let stopped = cx.stopped();
    let tail = tl.block_key(tl.blocks.len().saturating_sub(1)) == Some(key);
    let waiting =
        cx.s.waiting_perms
            .get(cx.asid)
            .map(Vec::as_slice)
            .unwrap_or_default();
    let awaiting = activity::awaiting(items, waiting, tail);
    let selected = cx.selected(key);
    let newest = summary.latest.map(|i| &items[i]);
    let newest_failed = newest.is_some_and(activity::failed);
    let mut line = row()
        .key("summary")
        .w_full()
        .h(32.0)
        // As a single call's row: the icons line up, grouped or not. The
        // open list below says the group is open; no disclosure arrow.
        .px(6.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.bg_accent.alpha(0.07));
    let mut label = String::new();
    if let Some(item) = newest {
        let (glyph, verb, target) = latest(cx, item);
        let tint = if newest_failed {
            k.c.danger.fg
        } else {
            k.c.text_accent
        };
        label = format!("{verb} {target}");
        line = line
            .child(icon(glyph, 13.0).color(tint).a11y_hidden())
            .child(
                text(verb)
                    .key("verb")
                    .font(k.ty.small_medium)
                    .color(tint)
                    .single_line(),
            )
            .child(
                text(target)
                    .key("step")
                    .font(k.ty.mono)
                    .color(k.c.text_base)
                    .single_line()
                    .truncate()
                    .shrink(),
            );
    }
    line = line.child(col().key("gap").grow(1.0));
    if awaiting.is_some() {
        line = line.child(
            text(cx.t("Waiting for approval"))
                .key("awaiting")
                .font(k.ty.small_medium)
                .color(k.c.warning.fg)
                .single_line(),
        );
    }
    if let Some(first) = summary.first_failed {
        let words = format!("{} {}", summary.failed, cx.t("failed"));
        let (asid, group, id) = (
            cx.asid.to_string(),
            key.to_string(),
            items[first].id.clone(),
        );
        line = line.child(
            k.interactive(
                row()
                    .key("failed")
                    .px(6.0)
                    .h(22.0)
                    .center_y()
                    .radius(k.radius.sm)
                    .fill(k.c.danger.fg.alpha(0.12))
                    .hover(k.c.danger.fg.alpha(0.2))
                    .child(
                        text(words.clone())
                            .font(k.ty.small_medium)
                            .color(k.c.danger.fg)
                            .single_line(),
                    ),
            )
            .cursor(Cursor::Pointer)
            .role("button")
            .label(words)
            .help(cx.t("Show the first failed call"))
            .on_press_tx(move |s: &mut UiState, tx: &mut rune::Tx| {
                s.reveal_in_group(&asid, &group, &id, tx)
            }),
        );
    }
    if !cx.narrow {
        if summary.added > 0 {
            line = line.child(super::chip(
                k,
                format!("+{}", summary.added),
                k.c.success.fg,
            ));
        }
        if summary.removed > 0 {
            line = line.child(super::chip(
                k,
                format!("−{}", summary.removed),
                k.c.danger.fg,
            ));
        }
        if let Some(ms) = summary.elapsed_ms().filter(|ms| *ms >= 1000) {
            line = line.child(
                text(seconds(ms))
                    .key("elapsed")
                    .font(k.ty.small)
                    .color(k.c.text_faint)
                    .single_line(),
            );
        }
    }
    // A run of thoughts alone names no count.
    let calls = if summary.calls > 0 {
        count(cx, summary.calls, "tool call", "tool calls")
    } else {
        String::new()
    };
    if !calls.is_empty() {
        line = line.child(
            text(calls.clone())
                .key("count")
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line(),
        );
    }
    if summary.running.is_some() {
        line = line.child(super::state_mark(
            cx,
            if stopped {
                CardState::Stopped
            } else {
                CardState::Running
            },
        ));
    }
    if selected {
        line = line.fill(k.c.surface_raised_hover);
    }
    let (asid, toggle) = (cx.asid.to_string(), key.to_string());
    let line = k
        .interactive(line)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(
            [label, calls]
                .join(" · ")
                .trim_end_matches(" · ")
                .to_string(),
        )
        .help(phrases(cx, &summary).join(" · "))
        .expanded(open)
        .on_press_tx(move |s: &mut UiState, tx: &mut rune::Tx| s.toggle_group(&asid, &toggle, tx));
    let mut block = col()
        .key(format!("group-{key}"))
        .w_full()
        .gap(4.0)
        .child(line);
    let shown: Vec<&TimelineItem> = if open {
        items.iter().filter(|i| !activity::invisible(i)).collect()
    } else {
        // Folded, only a call waiting for approval stays in view.
        activity::surfaced(awaiting)
            .into_iter()
            .map(|i| &items[i])
            .collect()
    };
    if !shown.is_empty() {
        let rows = shown
            .into_iter()
            .map(|item| super::part(cx, item).key(format!("in-{}", item.id)))
            .collect();
        block = block.child(rail(cx, if open { "calls" } else { "surfaced" }, rows));
    }
    let asid_sec = cx.asid.to_string();
    let key_sec = key.to_string();
    block.on_secondary_press(move |s: &mut UiState, press, tx: &mut rune::Tx| {
        s.row_menu = Some(crate::ui::RowMenu::at(&asid_sec, &key_sec, press, tx));
    })
}

pub fn view_server_group(
    cx: &Tcx,
    wrapper: &TimelineItem,
    group: &muqun_gateway::agents::ToolGroup,
) -> El {
    let k = cx.k;
    let key = group.group_id.as_str();
    let open = cx.is_open(key, false);
    let stopped = cx.stopped();
    let tl = cx.tl();
    let tail = tl
        .and_then(|t| t.items.last())
        .is_some_and(|last| last.id == wrapper.id);
    let waiting =
        cx.s.waiting_perms
            .get(cx.asid)
            .map(Vec::as_slice)
            .unwrap_or_default();
    let has_awaiting = !group.surfaced.is_empty()
        || (!waiting.is_empty()
            && (group.surfaced.iter().any(|item| match &item.part {
                AgentPart::Tool(call) => waiting.iter().any(|p| {
                    p.source_tool_call_id
                        .as_deref()
                        .is_some_and(|id| id == call.id || id == item.id)
                }),
                _ => false,
            }) || (tail
                && group.running
                && waiting.iter().any(|p| p.source_tool_call_id.is_none()))));
    let selected = cx.selected(key);
    let mut line = row()
        .key("summary")
        .w_full()
        .h(32.0)
        .px(6.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.bg_accent.alpha(0.07));
    let mut label = String::new();
    if let Some(item) = group.latest.as_deref() {
        let (glyph, verb, target) = latest(cx, item);
        let tint = if group.latest_failed {
            k.c.danger.fg
        } else {
            k.c.text_accent
        };
        label = format!("{verb} {target}");
        line = line
            .child(icon(glyph, 13.0).color(tint).a11y_hidden())
            .child(
                text(verb)
                    .key("verb")
                    .font(k.ty.small_medium)
                    .color(tint)
                    .single_line(),
            )
            .child(
                text(target)
                    .key("step")
                    .font(k.ty.mono)
                    .color(k.c.text_base)
                    .single_line()
                    .truncate()
                    .shrink(),
            );
    }
    line = line.child(col().key("gap").grow(1.0));
    if has_awaiting {
        line = line.child(
            text(cx.t("Waiting for approval"))
                .key("awaiting")
                .font(k.ty.small_medium)
                .color(k.c.warning.fg)
                .single_line(),
        );
    }
    if group.failed > 0 {
        let words = format!("{} {}", group.failed, cx.t("failed"));
        let first_id = group
            .first_failed_id
            .clone()
            .unwrap_or_else(|| group.first_item_id.clone());
        let (asid, gid) = (cx.asid.to_string(), key.to_string());
        line = line.child(
            k.interactive(
                row()
                    .key("failed")
                    .px(6.0)
                    .h(22.0)
                    .center_y()
                    .radius(k.radius.sm)
                    .fill(k.c.danger.fg.alpha(0.12))
                    .hover(k.c.danger.fg.alpha(0.2))
                    .child(
                        text(words.clone())
                            .font(k.ty.small_medium)
                            .color(k.c.danger.fg)
                            .single_line(),
                    ),
            )
            .cursor(Cursor::Pointer)
            .role("button")
            .label(words)
            .help(cx.t("Show the first failed call"))
            .on_press_tx(move |s: &mut UiState, tx: &mut rune::Tx| {
                s.reveal_in_group(&asid, &gid, &first_id, tx)
            }),
        );
    }
    if !cx.narrow {
        if group.added > 0 {
            line = line.child(super::chip(k, format!("+{}", group.added), k.c.success.fg));
        }
        if group.removed > 0 {
            line = line.child(super::chip(k, format!("−{}", group.removed), k.c.danger.fg));
        }
        if let Some(ms) = group.duration_ms.filter(|ms| *ms >= 1000) {
            line = line.child(
                text(seconds(ms))
                    .key("elapsed")
                    .font(k.ty.small)
                    .color(k.c.text_faint)
                    .single_line(),
            );
        }
    }
    let calls = if group.calls > 0 {
        count(cx, group.calls as usize, "tool call", "tool calls")
    } else {
        String::new()
    };
    if !calls.is_empty() {
        line = line.child(
            text(calls.clone())
                .key("count")
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line(),
        );
    }
    if group.running {
        line = line.child(super::state_mark(
            cx,
            if stopped {
                CardState::Stopped
            } else {
                CardState::Running
            },
        ));
    }
    if selected {
        line = line.fill(k.c.surface_raised_hover);
    }
    let help = if let Some(expanded) = tl.and_then(|t| t.expanded_groups.get(key)) {
        phrases(cx, &activity::summarize(expanded)).join(" · ")
    } else {
        calls.clone()
    };
    let (asid, toggle) = (cx.asid.to_string(), key.to_string());
    let line = k
        .interactive(line)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(
            [label, calls]
                .join(" · ")
                .trim_end_matches(" · ")
                .to_string(),
        )
        .help(help)
        .expanded(open)
        .on_press_tx(move |s: &mut UiState, tx: &mut rune::Tx| s.toggle_group(&asid, &toggle, tx));
    let mut block = col()
        .key(format!("group-{key}"))
        .w_full()
        .gap(4.0)
        .child(line);
    if open {
        if let Some(expanded) = tl.and_then(|t| t.expanded_groups.get(key)) {
            let rows: Vec<El> = expanded
                .iter()
                .filter(|i| !activity::invisible(i))
                .map(|item| super::part(cx, item).key(format!("in-{}", item.id)))
                .collect();
            if !rows.is_empty() {
                block = block.child(rail(cx, "calls", rows));
            }
        } else if let Some(single) = group.single_item.as_deref() {
            block = block.child(rail(
                cx,
                "calls",
                vec![super::part(cx, single).key(format!("in-{}", single.id))],
            ));
        } else if tl.is_some_and(|t| t.loading_groups.contains(key)) {
            let loading_row = row()
                .key("loading")
                .h(28.0)
                .px(6.0)
                .gap(8.0)
                .center_y()
                .child(crate::ui::art::ActivityMark::Standalone.build(k))
                .child(
                    text(cx.t("Loading tool calls…"))
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                );
            block = block.child(rail(cx, "calls", vec![loading_row]));
        } else if let Some(err) = tl.and_then(|t| t.group_errors.get(key)) {
            let retry_asid = cx.asid.to_string();
            let retry_gid = key.to_string();
            let err_row = row()
                .key("error")
                .px(6.0)
                .py(4.0)
                .gap(8.0)
                .center_y()
                .child(
                    text(err.clone())
                        .font(k.ty.small)
                        .color(k.c.danger.fg)
                        .truncate()
                        .shrink(),
                )
                .child(
                    rune_kit::Button::new(cx.t("Retry"))
                        .variant(rune_kit::ButtonVariant::Ghost)
                        .control_size(rune_kit::ControlSize::Small)
                        .on_press(move |s: &mut UiState| {
                            s.request_group_items(&retry_asid, &retry_gid);
                        })
                        .build(k),
                );
            block = block.child(rail(cx, "calls", vec![err_row]));
        }
    } else if !group.surfaced.is_empty() && !waiting.is_empty() {
        let rows: Vec<El> = group
            .surfaced
            .iter()
            .filter(|item| match &item.part {
                AgentPart::Tool(call) => {
                    waiting.iter().any(|p| {
                        p.source_tool_call_id
                            .as_deref()
                            .is_some_and(|id| id == call.id || id == item.id)
                    }) || (tail && waiting.iter().any(|p| p.source_tool_call_id.is_none()))
                }
                _ => false,
            })
            .map(|item| super::part(cx, item).key(format!("in-{}", item.id)))
            .collect();
        if !rows.is_empty() {
            block = block.child(rail(cx, "surfaced", rows));
        }
    }
    let asid_sec = cx.asid.to_string();
    let key_sec = key.to_string();
    block.on_secondary_press(move |s: &mut UiState, press, tx: &mut rune::Tx| {
        s.row_menu = Some(crate::ui::RowMenu::at(&asid_sec, &key_sec, press, tx));
    })
}

impl UiState {
    /// Open group `key` at its row `id` (a failure the folded line counts):
    /// selected, and the group scrolled into view.
    pub fn reveal_in_group(&mut self, asid: &str, key: &str, id: &str, tx: &mut rune::Tx) {
        tx.blur();
        self.draft.focused = false;
        let mut need_load = false;
        if let Some(tl) = self.timelines.get_mut(asid) {
            if !tl.is_open(key, false) {
                tl.flip(key);
            }
            tl.selected = Some(id.to_string());
            if tl.needs_group_load(key) {
                tl.pending_group_reveal
                    .insert(key.to_string(), id.to_string());
                need_load = true;
            }
            tl.rev += 1;
        }
        if need_load {
            self.request_group_items(asid, key);
        }
        tx.scroll_into_view(key.to_string());
    }
}
