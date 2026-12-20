//! The named Bot list in the Shepherd card of Settings › Agents: this
//! computer's Bots, and the editor for one of them.

use super::bots::{
    self, clean_line, Draft, DraftError, Listing, MaoBot, MaoBotSpec, MAX_FALLBACK, MAX_NAME_CHARS,
    MAX_ROLE_CHARS,
};
use super::*;
use rune_kit::TextArea;

const MODEL_MENU: &str = "bot-model";
const FALLBACK_MENU: &str = "bot-fallback";
/// Longest gateway text drawn in a row: a name, a role preview, a model.
const SHOWN_NAME: usize = 40;
const SHOWN_LINE: usize = 120;
const SHOWN_LABEL: usize = 80;

fn menu(key: &str) -> OpenMenu {
    OpenMenu::Setting(key.to_string())
}

fn draft_mut(s: &mut UiState) -> Option<&mut Draft> {
    s.orchestration.bots.draft.as_mut()
}

fn name_edit(s: &mut UiState) -> &mut TextEdit {
    let bots = &mut s.orchestration.bots;
    match bots.draft.as_mut() {
        Some(draft) => &mut draft.name,
        None => &mut bots.spare,
    }
}

fn role_edit(s: &mut UiState) -> &mut TextEdit {
    let bots = &mut s.orchestration.bots;
    match bots.draft.as_mut() {
        Some(draft) => &mut draft.role,
        None => &mut bots.spare,
    }
}

/// The agent a picker browses: the one picked in it, else `fallback`, else
/// the first usable agent.
fn browsed_agent(s: &UiState, fallback: Option<&str>) -> String {
    let usable = usable_agents(s);
    s.orchestration
        .pool_add_agent
        .as_deref()
        .filter(|id| usable.iter().any(|a| a.id == *id))
        .or(fallback)
        .map(str::to_string)
        .or_else(|| usable.first().map(|a| a.id.clone()))
        .unwrap_or_else(|| s.start_agent.clone())
}

fn open_picker(s: &mut UiState, key: &str, agent: Option<String>) {
    let agent = agent
        .or_else(|| usable_agents(s).first().map(|a| a.id.clone()))
        .unwrap_or_else(|| s.start_agent.clone());
    s.orchestration.pool_add_agent = Some(agent.clone());
    open_shepherd_model_picker(s, menu(key), &agent);
}

/// What the picker hands back, as a Bot's model: the draft's model, or one
/// more fallback.
fn pick(s: &mut UiState, key: &str, role: MaoRoleConfig) {
    s.menu = None;
    let Some(spec) = bots::role_spec(&role) else {
        return;
    };
    let Some(draft) = draft_mut(s) else {
        return;
    };
    if key == MODEL_MENU {
        // The computer stays while the agent does.
        let machine = draft
            .spec
            .as_ref()
            .filter(|held| held.agent == spec.agent)
            .and_then(|held| held.machine.clone());
        draft.spec = Some(MaoBotSpec { machine, ..spec });
    } else if draft.fallback.len() < MAX_FALLBACK && !draft.fallback.contains(&spec) {
        draft.fallback.push(spec);
    }
}

/// A model as the pool rows show it: agent, model, effort, computer.
fn spec_label(s: &UiState, spec: &MaoBotSpec) -> String {
    let language = s.cfg.general.language;
    let mut label = clean_line(&s.agent_name(&spec.agent), SHOWN_NAME);
    label.push_str(" · ");
    match bots::spec_role(spec).and_then(|role| role.model) {
        Some(model) => {
            let info = catalog_for_agent(s, &spec.agent)
                .and_then(|view| catalog_model_info(view, &model))
                .map(|i| i.name.as_str());
            label.push_str(&format_model_name(&model, "Default", info));
            if let Some(variant) = model.variant.as_deref() {
                label.push_str(" · ");
                label.push_str(&readable_catalog_id(variant));
            }
        }
        None => label.push_str(tr_ref(language, "Agent default model")),
    }
    if let Some(machine) = spec.machine.as_deref() {
        label.push_str(" @ ");
        label.push_str(machine);
    }
    clean_line(&label, SHOWN_LABEL)
}

/// A model pill that opens the picker, styled like the pool rows' pills.
fn pill(k: &Kit, key: String, label: String, open: bool, faint: bool) -> El {
    let ink = if open {
        k.c.text_accent
    } else if faint {
        k.c.text_faint
    } else {
        k.c.text_muted
    };
    row()
        .key(key)
        .h(26.0)
        .px(8.0)
        .gap(5.0)
        .center_y()
        .radius(k.radius.md)
        .fill(if open {
            k.c.bg_accent.alpha(0.12)
        } else {
            k.c.layer_02.alpha(0.55)
        })
        .focusable(true)
        .role("button")
        .expanded(open)
        .label(label.clone())
        .child(
            text(label)
                .font(k.ty.small)
                .color(ink)
                .single_line()
                .truncate(),
        )
}

/// The model picker behind `trigger`, writing into the draft.
fn picker(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    key: &'static str,
    trigger: El,
    current: Option<&MaoBotSpec>,
) -> El {
    let language = s.cfg.general.language;
    let open = s.menu == Some(menu(key));
    let agent = browsed_agent(s, current.map(|c| c.agent.as_str()));
    let agent_name = s.agent_name(&agent);
    let agents: Vec<(String, String)> = usable_agents(s)
        .iter()
        .map(|a| (a.id.clone(), s.agent_name(&a.id)))
        .collect();
    let current_model = current
        .filter(|c| c.agent == agent)
        .and_then(bots::spec_role)
        .and_then(|role| role.model);
    let discovery = s
        .agents
        .iter()
        .find(|a| a.id == agent)
        .map(|a| a.models.as_slice())
        .unwrap_or(&[]);
    let catalog = catalog_for_agent(s, &agent).map(|arc| arc.as_ref());
    let picker_key = format!("settings-bot-picker-{key}");
    let entry = move |agent: &str, model: Option<ModelRef>| MaoRoleConfig {
        agent: agent.to_string(),
        model,
        machine: None,
    };
    let (agent_default, agent_model, agent_variant) = (agent.clone(), agent.clone(), agent.clone());
    let (held_model, held_variant) = (current_model.clone(), current_model.clone());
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
            agent_id: &agent,
            agent_name: &agent_name,
            agents: &agents,
            catalog,
            discovery_models: discovery,
            current: current_model.as_ref(),
            allow_agent_default: true,
            agent_default_selected: current.is_some_and(|c| c.agent == agent && c.model.is_none()),
            toggle_active_variant: key == MODEL_MENU,
        },
        move |s, aid| {
            ensure_reviewer_catalog(s, &aid);
            s.orchestration.pool_add_agent = Some(aid);
            s.menu = Some(menu(key));
        },
        move |s| pick(s, key, entry(&agent_default, None)),
        move |s, provider_id, model_id| {
            let catalog = catalog_for_agent(s, &agent_model).map(|arc| arc.as_ref());
            let model = composer::choose_model(catalog, held_model.as_ref(), provider_id, model_id);
            pick(s, key, entry(&agent_model, Some(model)));
        },
        move |s, provider_id, model_id, variant| {
            let catalog = catalog_for_agent(s, &agent_variant).map(|arc| arc.as_ref());
            let mut model =
                composer::choose_model(catalog, held_variant.as_ref(), provider_id, model_id);
            model.variant = variant;
            pick(s, key, entry(&agent_variant, Some(model)));
        },
    )
}

fn bot_row(s: &UiState, k: &Kit, bot: &MaoBot, busy: bool) -> El {
    let language = s.cfg.general.language;
    let role_line = clean_line(bot.role.lines().next().unwrap_or_default(), SHOWN_LINE);
    let (edit_id, delete_id) = (bot.id.clone(), bot.id.clone());
    row()
        .key(format!("settings-bot-row-{}", bot.id))
        .w_full()
        .px(10.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .child(agents::mark(&bot.spec.agent, 14.0, s.dark))
        .child(
            text(clean_line(&bot.name, SHOWN_NAME))
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .single_line()
                .truncate()
                .min_w(0.0),
        )
        .child(
            text(role_line)
                .font(k.ty.caption())
                .color(k.c.text_faint)
                .single_line()
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            text(spec_label(s, &bot.spec))
                .font(k.ty.small)
                .color(k.c.text_muted)
                .single_line()
                .truncate(),
        )
        .child(
            Button::new(tr_ref(language, "Edit"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .disabled(busy)
                .on_press(move |s: &mut UiState| bots::begin_edit(s, &edit_id))
                .build(k)
                .key(format!("settings-bot-edit-{}", bot.id)),
        )
        .child(
            Button::new(tr_ref(language, "Delete"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .disabled(busy)
                .on_press(move |s: &mut UiState| bots::delete(s, &delete_id))
                .build(k)
                .key(format!("settings-bot-delete-{}", bot.id)),
        )
}

fn editor(s: &UiState, k: &Kit, layer: &mut Vec<El>, draft: &Draft) -> El {
    let language = s.cfg.general.language;
    let model_open = s.menu == Some(menu(MODEL_MENU));
    let model_label = draft
        .spec
        .as_ref()
        .map(|spec| spec_label(s, spec))
        .unwrap_or_else(|| tr(language, "Choose a model"));
    let model_trigger = k
        .interactive(pill(
            k,
            "settings-bot-model-btn".into(),
            model_label,
            model_open,
            draft.spec.is_none(),
        ))
        .on_press(move |s: &mut UiState| {
            if model_open {
                s.menu = None;
            } else {
                let agent = s
                    .orchestration
                    .bots
                    .draft
                    .as_ref()
                    .and_then(|d| d.spec.as_ref())
                    .map(|spec| spec.agent.clone());
                open_picker(s, MODEL_MENU, agent);
            }
        });
    let model_picker = picker(s, k, layer, MODEL_MENU, model_trigger, draft.spec.as_ref());

    let mut fallback_row = row().w_full().gap(6.0).center_y().flex_wrap().child(
        text(tr_ref(language, "Fallback models"))
            .font(k.ty.caption())
            .color(k.c.text_faint),
    );
    for (idx, spec) in draft.fallback.iter().enumerate() {
        fallback_row = fallback_row.child(
            row()
                .key(format!("settings-bot-fallback-{idx}"))
                .h(26.0)
                .pl(8.0)
                .gap(2.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_02.alpha(0.55))
                .child(
                    text(spec_label(s, spec))
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .single_line()
                        .truncate(),
                )
                .child(
                    Button::new("×")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| {
                            if let Some(draft) = draft_mut(s) {
                                if idx < draft.fallback.len() {
                                    draft.fallback.remove(idx);
                                }
                            }
                        })
                        .build(k)
                        .key(format!("settings-bot-fallback-rm-{idx}")),
                ),
        );
    }
    if draft.fallback.len() < MAX_FALLBACK {
        let open = s.menu == Some(menu(FALLBACK_MENU));
        let trigger = Button::new(tr_ref(language, "+ Fallback"))
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .expanded(open)
            .on_press(move |s: &mut UiState| {
                if open {
                    s.menu = None;
                } else {
                    open_picker(s, FALLBACK_MENU, None);
                }
            })
            .build(k)
            .key("settings-bot-fallback-add");
        fallback_row = fallback_row.child(picker(s, k, layer, FALLBACK_MENU, trigger, None));
    }

    let role_chars = draft.role.text.chars().count();
    let name_chars = draft.name.text.chars().count();
    let role_over = role_chars > MAX_ROLE_CHARS;
    let name_over = name_chars > MAX_NAME_CHARS;
    let error = draft.error.as_ref().map(|error| match error {
        DraftError::NameTaken => tr(language, "A Bot with this name already exists"),
        DraftError::Stale => tr(language, "Changed on another device; showing the latest"),
        DraftError::Gone => tr(
            language,
            "This Bot was deleted on another device; saving creates it again",
        ),
        DraftError::Refused(reason) => reason.clone(),
    });
    let can_save = bots::can_save(draft);
    let counter = |count: usize, max: usize| {
        text(format!("{count}/{max}"))
            .font(k.ty.caption())
            .color(if count > max {
                k.c.danger.fg
            } else {
                k.c.text_faint
            })
    };

    let mut actions = row().w_full().gap(8.0).center_y();
    if let Some(error) = error {
        actions = actions.child(
            text(error)
                .font(k.ty.small)
                .color(k.c.danger.fg)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        );
    } else {
        actions = actions.child(el().grow(1.0));
    }
    actions = actions
        .child(
            Button::new(tr_ref(language, "Cancel"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(bots::cancel)
                .build(k)
                .key("settings-bot-cancel"),
        )
        .child(
            Button::new(if draft.saving {
                tr_ref(language, "Saving…")
            } else {
                tr_ref(language, "Save")
            })
            .variant(ButtonVariant::Submit)
            .control_size(ControlSize::Small)
            .disabled(!can_save)
            .on_press(bots::save)
            .build(k)
            .key("settings-bot-save"),
        );

    col()
        .key(format!(
            "settings-bot-editor-{}",
            draft.id.as_deref().unwrap_or("new")
        ))
        .w_full()
        .px(10.0)
        .py(8.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    el().grow(1.0).min_w(0.0).child(
                        TextInput::new(&draft.name)
                            .label(tr_ref(language, "Name"))
                            .placeholder(tr_ref(language, "Name"))
                            .width(None)
                            .invalid(name_over)
                            .disabled(draft.saving)
                            .on_edit(name_edit)
                            .build(k)
                            .key("settings-bot-name"),
                    ),
                )
                .child(counter(name_chars, MAX_NAME_CHARS))
                .child(model_picker),
        )
        .child(
            TextArea::new(&draft.role)
                .label(tr_ref(language, "Role"))
                .placeholder(tr_ref(language, "What this Bot does, in a few sentences"))
                .width(None)
                .auto_grow(2, 6)
                .invalid(role_over)
                .disabled(draft.saving)
                .on_edit(role_edit)
                .build(k)
                .key("settings-bot-role"),
        )
        .child(
            row()
                .w_full()
                .child(el().grow(1.0))
                .child(counter(role_chars, MAX_ROLE_CHARS)),
        )
        .child(fallback_row)
        .child(actions)
}

/// The Bots part of the Shepherd card: nothing unless the shown computer's
/// gateway listed its Bots.
pub(super) fn section(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let Some(Listing::Listed(list)) = s.orchestration.bots.by_computer.get(&shown_computer(s))
    else {
        return el();
    };
    let language = s.cfg.general.language;
    let draft = s.orchestration.bots.draft.as_ref();
    let mut rows = col().w_full().gap(6.0);
    if list.is_empty() && draft.is_none() {
        rows = rows.child(
            row()
                .w_full()
                .px(10.0)
                .py(8.0)
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_weak)
                .child(
                    text(tr_ref(language, "No named Bots yet."))
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .wrap()
                        .grow(1.0),
                ),
        );
    }
    for bot in list {
        match draft {
            Some(d) if d.id.as_deref() == Some(bot.id.as_str()) => {
                // After a stale save, the stored Bot shows above the
                // person's draft.
                if d.error == Some(DraftError::Stale) {
                    rows = rows.child(bot_row(s, k, bot, true));
                }
                rows = rows.child(editor(s, k, layer, d));
            }
            _ => rows = rows.child(bot_row(s, k, bot, draft.is_some_and(|d| d.saving))),
        }
    }
    // A new Bot, or an edit whose Bot is not listed: never left undrawn.
    let unlisted = |d: &&Draft| {
        d.id.as_deref()
            .is_none_or(|id| !list.iter().any(|b| b.id == id))
    };
    if let Some(d) = draft.filter(unlisted) {
        rows = rows.child(editor(s, k, layer, d));
    }

    col()
        .key("settings-bots")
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
                            text("Bots")
                                .font(k.ty.small_medium)
                                .color(k.c.text_base),
                        )
                        .child(
                            text(tr_ref(
                                language,
                                "Named Bots keep their name and role. Choose one on Home to lead a session, or let the Lead hand work to it.",
                            ))
                            .font(k.ty.caption())
                            .color(k.c.text_faint)
                            .wrap(),
                        ),
                )
                .child(
                    Button::new(tr_ref(language, "+ New Bot"))
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .disabled(draft.is_some())
                        .on_press(bots::begin_new)
                        .build(k)
                        .key("settings-bot-new"),
                ),
        )
        .child(rows)
}
