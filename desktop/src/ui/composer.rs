//! The session (and Home) composer: draft, attachments, queue, model / mode /
//! branch pills, and the `@` / `$` / `/` popups.

use std::path::{Path, PathBuf};

use muqun_gateway::agents::{AgentSessionId, ModelRef};
use rune::{col, el, row, text, Cursor, El, ImageCache, PillStyle, SurfaceFit, TextEdit, Tx};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Kit, Menu, MenuItem, ScrollBar,
    TextArea, TextInput,
};

use super::copy::tr_ref;
use super::{OpenMenu, Slot, UiState};
use crate::config::ConfigEdit;
use crate::model::commands::Command;
use crate::model::compose::{ComposeCommand, Deliver, Source, Target};

/// Chip thumbnail size (fits cleanly inside a 32–34pt rounded chip without touching its corners).
const CHIP_THUMB_W: f32 = 32.0;
const CHIP_THUMB_H: f32 = 22.0;
/// Unified height for queued/steer composer chips and their adjacent action buttons.
const QUEUED_CHIP_H: f32 = 34.0;

/// Rows shown per page in paginated `@` mention tabs (Sessions & Files).
const MENTION_PAGE_SIZE: usize = 10;

pub(crate) fn fresh(text: impl Into<String>) -> TextEdit {
    let mut edit = TextEdit::new(text).rich();
    edit.focused = true;
    edit
}

pub use super::icons::catalog::{
    COMPOSER_ACCEPT_SUGGESTION as ACCEPT_SUGGESTION, COMPOSER_DROP as DROP_ICON,
    COMPOSER_PHOTO as PHOTO, COMPOSER_SEND as SEND,
};

/// Active predicted next-step prompt for the focused session composer when the
/// field is completely empty (independent of whether the session is idle or busy).
pub fn active_prompt_suggestion(s: &UiState) -> Option<&str> {
    if !s.draft.text.is_empty()
        || !s.staged.is_empty()
        || s.voice.is_some()
        || s.pending_submit.is_some()
    {
        return None;
    }
    s.current()?
        .prompt_suggestion
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// Active predicted next-step prompt for an unfocused split-view session tile.
pub fn parked_prompt_suggestion(s: &UiState, tile_idx: usize) -> Option<&str> {
    let tile = s.tiles.get(tile_idx)?;
    let asid = tile.asid.as_deref()?;
    if !tile.slot.draft.text.is_empty()
        || !tile.slot.staged.is_empty()
        || s.pending_submit.is_some()
    {
        return None;
    }
    s.session_by_id(asid)?
        .prompt_suggestion
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// Fill the active session's `prompt_suggestion` into the composer draft as
/// normal editable text without submitting it.
pub fn accept_prompt_suggestion(s: &mut UiState) -> bool {
    let Some(suggestion) = active_prompt_suggestion(s).map(str::to_owned) else {
        return false;
    };
    s.draft = fresh(suggestion);
    let end = s.draft.text.len();
    s.draft.set_caret(end);
    s.draft.focused = true;
    on_draft_change(s, Slot::Session);
    s.persist_draft(Slot::Session);
    true
}

/// Highest plain-text `[Image #K]` number outside `image:*` pill ranges in `draft`.
fn max_plain_image_placeholder(draft: &TextEdit) -> usize {
    let pill_ranges: Vec<std::ops::Range<usize>> = draft
        .pills()
        .filter(|(_, id)| id.starts_with("image:"))
        .map(|(r, _)| r)
        .collect();
    let text = draft.text.as_str();
    let prefix = "[Image #";
    let mut max_n = 0_usize;
    let mut offset = 0_usize;
    while let Some(rel) = text[offset..].find(prefix) {
        let abs = offset + rel;
        let after_start = abs + prefix.len();
        if let Some(end_rel) = text[after_start..].find(']') {
            let abs_end = after_start + end_rel + 1;
            let inside_pill = pill_ranges
                .iter()
                .any(|r| r.start <= abs && abs_end <= r.end);
            if !inside_pill {
                let digits = &text[after_start..after_start + end_rel];
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(n) = digits.parse::<usize>() {
                        max_n = max_n.max(n);
                    }
                }
            }
            offset = abs_end;
        } else {
            offset = after_start;
        }
    }
    max_n
}

/// Renumber all `image:*` pills in `draft` to sequential 1-based `[Image #N]`
/// labels after `unpilled_images` / plain-text `[Image #K]` placeholders,
/// preserving the editor's caret and selection. Returns the number assigned to
/// `inserted_token` (or the highest pill number when `None`).
pub fn renumber_image_pills(
    draft: &mut TextEdit,
    unpilled_images: usize,
    inserted_token: Option<u64>,
) -> usize {
    let base = unpilled_images.max(max_plain_image_placeholder(draft));
    let pills: Vec<(std::ops::Range<usize>, String)> = draft
        .pills()
        .filter(|(_, id)| id.starts_with("image:"))
        .map(|(r, id)| (r, id.to_owned()))
        .collect();
    if pills.is_empty() {
        return base;
    }
    let target_id = inserted_token.map(|t| format!("image:{t}"));
    let mut assigned = base + pills.len();
    let (mut anchor, mut focus) = draft.range();
    let mut updates = Vec::new();
    for (idx, (range, id)) in pills.into_iter().enumerate() {
        let num = base + idx + 1;
        if target_id.as_deref() == Some(id.as_str()) {
            assigned = num;
        }
        let expected = format!("[Image #{num}]");
        if draft.text.get(range.clone()) != Some(expected.as_str()) {
            updates.push((range, id, expected));
        }
    }
    if !updates.is_empty() {
        for (range, id, expected) in updates.into_iter().rev() {
            let old_len = range.end - range.start;
            let new_len = expected.len();
            draft.replace_with_pill(range.clone(), id, &expected);
            let adjust = |pos: usize| -> usize {
                if pos >= range.end {
                    (pos + new_len).saturating_sub(old_len)
                } else if pos > range.start {
                    range.start + new_len
                } else {
                    pos
                }
            };
            anchor = adjust(anchor);
            focus = adjust(focus);
        }
        let clamp = draft.text.len();
        draft.set_selection(anchor.min(clamp), focus.min(clamp));
    }
    assigned
}

/// Keep pilled image attachments in `staged` ordered identically to the
/// document order of `image:<token>` pills in `draft`, after any unpilled images.
fn sync_staged_image_order(draft: &TextEdit, staged: &mut Vec<crate::model::compose::StagedFile>) {
    if staged.len() <= 1 {
        return;
    }
    let pill_order: Vec<u64> = draft
        .pills()
        .filter_map(|(_, id)| id.strip_prefix("image:")?.parse::<u64>().ok())
        .collect();
    if pill_order.is_empty() {
        return;
    }
    let mut non_pilled_or_docs = Vec::with_capacity(staged.len());
    let mut pilled_images = Vec::new();
    for file in staged.drain(..) {
        if file.image && file.draft_token.is_some() {
            pilled_images.push(file);
        } else {
            non_pilled_or_docs.push(file);
        }
    }
    pilled_images.sort_by_key(|f| {
        f.draft_token
            .and_then(|t| pill_order.iter().position(|&p| p == t))
            .unwrap_or(usize::MAX)
    });
    staged.extend(non_pilled_or_docs);
    staged.extend(pilled_images);
}

pub(super) fn sync_composer_images(
    s: &mut UiState,
    slot: Slot,
    inserted_token: Option<u64>,
) -> usize {
    let unpilled_images = staged_of(s, slot)
        .iter()
        .filter(|f| f.image && f.draft_token.is_none())
        .count();
    let assigned = renumber_image_pills(draft_of_mut(s, slot), unpilled_images, inserted_token);
    let draft_snapshot = draft_of(s, slot).clone();
    sync_staged_image_order(&draft_snapshot, staged_of_mut(s, slot));
    assigned
}

#[cfg(test)]
pub fn insert_image_pill(draft: &mut TextEdit, token: u64) -> usize {
    let (_, b) = draft.range();
    let tail_space = draft.text.get(b..).is_some_and(|t| t.starts_with(' '));
    draft.insert_pill(format!("image:{token}"), "[Image #1]");
    if !tail_space {
        draft.insert(" ");
    }
    renumber_image_pills(draft, 0, Some(token))
}

pub fn insert_staged_image_pill(s: &mut UiState, token: u64) -> usize {
    let slot = if s.mode == super::Mode::Session {
        Slot::Session
    } else {
        Slot::Start
    };
    {
        let draft = draft_of_mut(s, slot);
        let (_, b) = draft.range();
        let tail_space = draft.text.get(b..).is_some_and(|t| t.starts_with(' '));
        draft.insert_pill(format!("image:{token}"), "[Image #1]");
        if !tail_space {
            draft.insert(" ");
        }
    }
    sync_composer_images(s, slot, Some(token))
}

pub fn stage_png(s: &mut UiState, png: Vec<u8>) {
    let id = s.next_token;
    let (computer, target) = if s.mode == super::Mode::Session {
        (s.active_session_computer(), s.selected.clone())
    } else {
        (s.current_computer().to_owned(), None)
    };
    if !cfg!(test) {
        let preview = std::env::temp_dir().join(format!(
            "muqun-paste-preview-{}-{id}.png",
            std::process::id()
        ));
        if std::fs::write(&preview, &png).is_ok() {
            s.pending_image_previews.insert(id, preview);
        }
    }
    s.pending_file_targets
        .insert(id, (computer.clone(), target));
    s.pending_image_uploads.insert(id);
    s.next_token += 1;
    s.send(Command::Compose(ComposeCommand::Stage {
        id,
        name: "pasted.png".into(),
        source: Source::Png(png),
        computer: Some(computer),
    }));
}

pub fn stage_path(s: &mut UiState, path: PathBuf) {
    let id = s.next_token;
    let (target_computer, target) = if s.mode == super::Mode::Session {
        (s.active_session_computer(), s.selected.clone())
    } else {
        (s.current_computer().to_owned(), None)
    };
    if crate::model::compose::image_name(&path.to_string_lossy()) && path.is_file() {
        s.pending_image_previews.insert(id, path.clone());
    }
    s.pending_file_targets
        .insert(id, (target_computer.clone(), target));
    s.next_token += 1;
    let name = path
        .file_name()
        .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
    s.send(Command::Compose(ComposeCommand::Stage {
        id,
        name,
        source: Source::Path(path),
        computer: Some(target_computer),
    }));
}

/// Attach files dropped from the OS or file manager into the active draft.
pub fn attach_dropped_files(s: &mut UiState, files: &[PathBuf]) {
    s.drop_hover = false;
    if files.is_empty() {
        return;
    }
    for path in files {
        let is_img = crate::model::compose::image_name(&path.to_string_lossy());
        let token = s.next_token;
        stage_path(s, path.clone());
        if is_img {
            s.pending_image_uploads.insert(token);
            insert_staged_image_pill(s, token);
        }
    }
}

/// Parse `file://` URIs from Linux/GTK file-manager clipboard formats such as
/// `x-special/gnome-copied-files` (`copy\nfile:///path/to/image.png`).
pub(crate) fn parse_copied_file_uris(raw: &[u8]) -> Vec<PathBuf> {
    let Ok(text) = std::str::from_utf8(raw) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || matches!(line, "copy" | "cut") {
                return None;
            }
            let rest = line.strip_prefix("file://")?;
            let path_part = rest
                .strip_prefix("localhost/")
                .map_or(rest, |_| &rest["localhost".len()..]);
            let decoded = percent_decode_path(path_part)?;
            let path = PathBuf::from(decoded);
            path.is_file().then_some(path)
        })
        .collect()
}

fn percent_decode_path(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Ctrl/Cmd+V into the draft: stage copied files or a clipboard image; leave
/// plain text to the editor. Returns true when the paste was consumed.
pub fn take_paste(s: &mut UiState, content: &rune::ClipboardContent) -> bool {
    let files = content.files();
    if !files.is_empty() {
        attach_dropped_files(s, files);
        super::fx::trigger_typing_pulse();
        return true;
    }
    for mime in [
        "x-special/gnome-copied-files",
        "x-special/mate-copied-files",
        "text/uri-list",
    ] {
        if let Some(raw) = content.custom_type(mime) {
            let extra_files = parse_copied_file_uris(raw);
            if !extra_files.is_empty() {
                attach_dropped_files(s, &extra_files);
                super::fx::trigger_typing_pulse();
                return true;
            }
        }
    }
    if let Some(image) = content.image() {
        let token = s.next_token;
        stage_png(s, image.png().to_vec());
        insert_staged_image_pill(s, token);
        super::fx::trigger_typing_pulse();
        return true;
    }
    false
}

/// Root-window paste fallback when neither `"draft"` nor `"start-draft"` holds
/// keyboard focus (for example right after taking a screenshot, Alt-Tabbing, or
/// clicking the session timeline or split-pane header).
pub fn take_window_paste(s: &mut UiState, content: &rune::ClipboardContent, tx: &mut Tx) {
    if s.gateway_setup.is_some()
        || s.palette.is_some()
        || s.keys_sheet.is_some()
        || s.pairing_target.is_some()
        || s.zoom.is_some()
        || s.rename_asid.is_some()
        || s.active_plugin_modal.is_some()
        || s.is_terminal_focused()
        || s.search.focused
        || s.timeline_search.active
    {
        return;
    }
    let slot = match s.mode {
        super::Mode::Session if s.selected.is_some() && s.active_plugin_page.is_none() => {
            s.draft.focused = true;
            s.term.sink.focused = false;
            tx.focus("draft", false);
            Slot::Session
        }
        super::Mode::Home if s.active_plugin_page.is_none() => {
            s.start_draft.focused = true;
            s.term.sink.focused = false;
            tx.focus("start-draft", false);
            Slot::Start
        }
        _ => return,
    };
    if take_paste(s, content) {
        return;
    }
    let text = content.text();
    if !text.is_empty() {
        draft_of_mut(s, slot).insert(text);
        on_draft_change(s, slot);
    }
}

/// Catalogue for the active composer surface.
fn catalog_of(s: &UiState, slot: Slot) -> Option<&crate::hub::CatalogView> {
    match slot {
        Slot::Session => s.catalog.as_deref(),
        Slot::Start => s.start_catalog.as_deref(),
    }
}

fn draft_of(s: &UiState, slot: Slot) -> &TextEdit {
    match slot {
        Slot::Session => &s.draft,
        Slot::Start => &s.start_draft,
    }
}

pub(super) fn staged_of(s: &UiState, slot: Slot) -> &[crate::model::compose::StagedFile] {
    match slot {
        Slot::Session => &s.staged,
        Slot::Start => &s.start_staged,
    }
}

pub(super) fn staged_of_mut(
    s: &mut UiState,
    slot: Slot,
) -> &mut Vec<crate::model::compose::StagedFile> {
    match slot {
        Slot::Session => &mut s.staged,
        Slot::Start => &mut s.start_staged,
    }
}

pub(super) fn has_pending_staging(s: &UiState, slot: Slot) -> bool {
    let draft = draft_of(s, slot);
    let (active_comp, target) = match slot {
        Slot::Start => (s.current_computer().to_owned(), None),
        Slot::Session => (s.active_session_computer(), s.selected.as_ref()),
    };
    draft.pills().any(|(_, id)| {
        id.strip_prefix("image:")
            .and_then(|id| id.parse().ok())
            .is_some_and(|id| s.pending_image_uploads.contains(&id))
    }) || s
        .pending_file_targets
        .iter()
        .any(|(id, (computer, session))| {
            !s.pending_image_uploads.contains(id)
                && computer == &active_comp
                && session.as_ref() == target
        })
}

pub(super) fn ready_to_send(s: &UiState, slot: Slot) -> bool {
    let draft = draft_of(s, slot);
    (!draft.text.trim().is_empty() || !staged_of(s, slot).is_empty())
        && !has_pending_staging(s, slot)
}

fn draft_of_mut(s: &mut UiState, slot: Slot) -> &mut TextEdit {
    match slot {
        Slot::Session => &mut s.draft,
        Slot::Start => &mut s.start_draft,
    }
}

/// Active agent discovery entry for `slot`, when discovery has reported it.
fn agent_descriptor(
    s: &UiState,
    slot: Slot,
) -> Option<&muqun_gateway::platform::discovery::AgentDiscoveryInfo> {
    let (id, agents) = match slot {
        Slot::Session => {
            let info = s.current()?;
            (info.agent_id.as_str(), s.agents_for_session(&info.asid.0))
        }
        Slot::Start => (s.start_agent.as_str(), s.agents.as_slice()),
    };
    if id.is_empty() {
        return None;
    }
    agents.iter().find(|a| a.id == id || a.kind == id)
}

fn can_slash_commands(s: &UiState, slot: Slot) -> bool {
    agent_descriptor(s, slot).is_none_or(|a| a.features.slash_commands)
}

fn can_skills(s: &UiState, slot: Slot) -> bool {
    agent_descriptor(s, slot).is_none_or(|a| a.features.skills)
}

fn can_mention_files(s: &UiState, slot: Slot) -> bool {
    agent_descriptor(s, slot).is_none_or(|a| {
        a.features
            .extra
            .get("fileMentions")
            .and_then(serde_json::Value::as_bool)
            != Some(false)
    })
}

fn agent_supports_scoped_computer_tools(
    a: &muqun_gateway::platform::discovery::AgentDiscoveryInfo,
) -> bool {
    matches!(
        a.status,
        muqun_gateway::platform::discovery::AgentAvailability::Connected
            | muqun_gateway::platform::discovery::AgentAvailability::Reachable
    ) && a
        .features
        .extra
        .get("scopedSessionCredentials")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

fn can_mention_computers(s: &UiState, slot: Slot) -> bool {
    match slot {
        Slot::Start => agent_descriptor(s, slot).is_none_or(|a| {
            a.features
                .extra
                .get("computerTools")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
                || agent_supports_scoped_computer_tools(a)
        }),
        Slot::Session => agent_descriptor(s, slot).is_none_or(|a| {
            a.features
                .extra
                .get("computerTools")
                .and_then(serde_json::Value::as_bool)
                != Some(false)
                || agent_supports_scoped_computer_tools(a)
        }),
    }
}

/// Filter `computer_ids` for direct `/prompt` submission when talking to an
/// older Gateway that still reports `computerTools: false` while withholding a
/// shared runtime token on a `scopedSessionCredentials: true` provider.
pub(super) fn prompt_wire_computer_ids(
    s: &UiState,
    slot: Slot,
    computer_ids: Vec<String>,
) -> Vec<String> {
    if computer_ids.is_empty() {
        return computer_ids;
    }
    let withheld_legacy = agent_descriptor(s, slot).is_some_and(|a| {
        a.features
            .extra
            .get("computerTools")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
            && agent_supports_scoped_computer_tools(a)
    });
    if withheld_legacy {
        Vec::new()
    } else {
        computer_ids
    }
}

/// Computers `@` may offer for `slot` (App `mentionComputers`): only the active
/// gateway's linked peers (never unlinked paired profiles from `cfg.computers`).
/// Home includes the current computer too; an already-open session lists linked peers.
pub(super) fn mention_computers(s: &UiState, slot: Slot) -> Vec<crate::hub::PeerMention> {
    if !can_mention_computers(s, slot) {
        return Vec::new();
    }
    s.peers
        .iter()
        .filter(|p| !p.name.is_empty() && (slot == Slot::Start || !p.current))
        .cloned()
        .collect()
}

/// Resolve `@computer` mentions in `text` into immutable `computer_ids` for wire delivery.
pub(super) fn resolve_prompt_computers(
    s: &UiState,
    slot: Slot,
    text: &str,
) -> Result<Vec<String>, String> {
    let offered = mention_computers(s, slot);
    crate::model::composer_mentions::resolve_computer_ids(text, &offered)
}

/// What `text` delivers — App `readSlashCommand` / `readSkillInvocation`.
/// Attachments force a plain prompt (App: slash/skill only when `!hasAttachments`).
pub(super) fn deliver_of(s: &UiState, slot: Slot, text: &str, has_attachments: bool) -> Deliver {
    deliver_of_catalog(
        catalog_of(s, slot),
        text,
        has_attachments,
        can_slash_commands(s, slot),
        can_skills(s, slot),
    )
}

fn deliver_of_catalog(
    catalog: Option<&crate::hub::CatalogView>,
    text: &str,
    has_attachments: bool,
    allow_commands: bool,
    allow_skills: bool,
) -> Deliver {
    use crate::model::composer_popup::{read_skill_invocation, read_slash_command, SlashCommand};
    if has_attachments {
        return Deliver::Prompt(text.to_string());
    }
    let Some(view) = catalog else {
        return Deliver::Prompt(text.to_string());
    };
    let command_names: Vec<&str> = if allow_commands {
        view.catalog
            .commands
            .iter()
            .map(|c| c.name.as_str())
            .collect()
    } else {
        Vec::new()
    };
    let slash_skills: Vec<&str> = if allow_skills {
        view.catalog
            .skills
            .iter()
            .filter(|k| k.slash)
            .map(|k| k.id.as_str())
            .collect()
    } else {
        Vec::new()
    };
    if let Some(cmd) = read_slash_command(text, &command_names, &slash_skills) {
        return match cmd {
            SlashCommand::Server { name, args } => Deliver::Command { name, args },
            SlashCommand::Skill { name, args } => Deliver::Skill { name, args },
        };
    }
    if allow_skills {
        let all_skills: Vec<&str> = view.catalog.skills.iter().map(|k| k.id.as_str()).collect();
        if let Some((name, args)) = read_skill_invocation(text, &all_skills) {
            return Deliver::Skill { name, args };
        }
    }
    Deliver::Prompt(text.to_string())
}

/// App toast: agent skills take no wire arguments (shown only after acceptance).
pub(super) fn toast_skill_args(s: &mut UiState, args: &str) {
    if args.is_empty() {
        return;
    }
    s.toast(
        "Skill started",
        Some(format!(
            "“{args}” was not sent: a skill takes no arguments."
        )),
    );
}

/// A compact floating capsule for the active project or session controls.
pub fn context_capsule(k: &Kit, look: &crate::theme::look::Look, content: El) -> El {
    look.panel(k, content.px(6.0).py(5.0), k.radius.xl)
}

/// A borderless frosted surface with a silky animated theme-accent gradient
/// aura on focus (zero hard border stroke).
pub fn composer_card(
    k: &Kit,
    look: &crate::theme::look::Look,
    card: El,
    focused: bool,
    busy: bool,
    drop_hover: bool,
) -> El {
    composer_card_sized(k, look, card, focused, busy, drop_hover, false)
}

/// [`composer_card`] scaled for either the spacious single-session surface or
/// a compact multi-tile inline surface.
pub fn composer_card_sized(
    k: &Kit,
    look: &crate::theme::look::Look,
    card: El,
    focused: bool,
    busy: bool,
    drop_hover: bool,
    compact: bool,
) -> El {
    let active = focused || drop_hover;
    let radius = if compact { k.radius.lg } else { k.radius.xl };
    let [c0, _, _] = look.highlight_colors(k);
    let card = look
        .panel(k, card, radius)
        .border(0.0, c0.alpha(0.0))
        .box_shadow(rune::Shadow {
            x: 0.0,
            y: if active { 8.0 } else { 4.0 },
            blur: if active { 26.0 } else { 18.0 },
            spread: -8.0,
            color: k.c.black.alpha(if look.dark { 0.44 } else { 0.09 }),
            inset: false,
        })
        .motion(look.focus_fade());
    let fx_ready = look.effects && super::fx::fx_enabled();
    let show_border = active && look.focus_border;
    let gpu_aura = show_border && fx_ready;
    let card = look.glow(card, c0, if show_border && !gpu_aura { 0.28 } else { 0.0 });
    // Always wrap `card` in the same unclipped outer shell regardless of focus
    // so `"draft"` never changes tree depth (preserving native click/paste focus)
    // while `Electric` / `Plasma` / `Neon` / `Theme` outer rims and full-card
    // launch bursts are never clipped by `panel`.
    let mut shell = el().w_full().radius(radius).child(card.w_full());
    if gpu_aura {
        let aura = if busy && look.motion {
            el().key("composer-energy")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .radius(radius)
                .effect(super::fx::COMPOSER_RIM)
                .effect_bleed(22.0)
                .effect_data(super::fx::data(c0, 1.0))
                .inert()
                .a11y_hidden()
        } else {
            el().key("composer-focus-aura")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .radius(radius)
                .effect(super::fx::FOCUS_AURA)
                .effect_bleed(20.0)
                .effect_data(super::fx::data(c0, 1.0))
                .inert()
                .a11y_hidden()
        };
        shell = shell.child(aura);
    }
    if active && fx_ready {
        shell = shell.child(super::fx::composer_launch_slot(
            "composer-launch",
            radius,
            c0,
        ));
    }
    shell
}

/// A composer card (a [`Look::panel`](crate::theme::look::Look::panel))
/// while its field has focus: the surface a faint step toward the accent.
#[allow(dead_code)]
pub fn focus_tone(k: &Kit, look: &crate::theme::look::Look, card: El, focused: bool) -> El {
    composer_card(k, look, card, focused, false, false)
}

/// The kit a composer's text field is built with: the field draws no box of
/// its own (fill, shadow, focus ring), so the composer card around it is the
/// one surface and the one focus mark. Selection contrast is boosted so
/// double-click and drag selections stand out clearly against the card fill.
#[cfg(test)]
pub fn bare_field(k: &Kit) -> Kit {
    bare_field_sized(k, false)
}

/// [`bare_field`] with tighter vertical padding when embedded in a `28pt`
/// single-row inline compact tile bar.
pub fn bare_field_sized(k: &Kit, compact: bool) -> Kit {
    let mut bare = k.clone();
    bare.blend_over = None;
    bare.c.bg_base = k.c.bg_base.alpha(0.0);
    bare.c.hover = k.c.hover.alpha(0.0);
    bare.c.border_focus = k.c.border_focus.alpha(0.0);
    bare.c.text_accent = if k.dark {
        k.c.bg_accent.mix(k.c.white, 0.25)
    } else {
        k.c.bg_accent.mix(k.c.text_accent, 0.5)
    };
    bare.elevation.button_neutral = Vec::new();
    if compact {
        let base_metrics = bare
            .metrics
            .text_area
            .unwrap_or_else(|| rune_kit::TextAreaMetrics::kit(&bare));
        bare.metrics.text_area = Some(rune_kit::TextAreaMetrics {
            padding: 5.0,
            ..base_metrics
        });
    }
    bare
}

/// No selection and the caret after the last character.
pub fn caret_at_end(edit: &rune::TextEdit) -> bool {
    edit.range() == (edit.text.len(), edit.text.len())
}

pub fn submit_session(s: &mut UiState) {
    send_session(s, false);
}

/// Send the draft to run after the current turn (Alt+Enter while busy).
pub fn queue_session(s: &mut UiState) {
    send_session(s, true);
}

fn send_session(s: &mut UiState, queue: bool) {
    let text = s.draft.text.trim().to_string();
    if !ready_to_send(s, Slot::Session) {
        if let Some(asid) = s
            .selected
            .clone()
            .filter(|_| has_pending_staging(s, Slot::Session) && s.pending_submit.is_none())
        {
            s.pending_staged_send = Some((
                Slot::Session,
                s.active_session_computer(),
                Some(asid),
                queue,
            ));
            s.status = "Uploading…".into();
        }
        return;
    }
    s.pending_staged_send = None;
    let Some(asid) = s.selected.clone() else {
        s.status = "Pick a session first".into();
        return;
    };
    if s.pending_start
        .as_ref()
        .is_some_and(|(pending, _)| *pending == asid)
    {
        return;
    }
    if let Some((bots, text)) = extract_bot_messages(s, Slot::Session) {
        super::fx::trigger_send_burst();
        send_bot_messages(s, Slot::Session, &bots, text);
        return;
    }
    let busy = s.busy() || !s.queue.is_empty();
    let is_mao_session = super::orchestration::is_session_mao_enabled(s, &asid);
    let attachments: Vec<String> = s.staged.iter().map(|f| f.path.clone()).collect();
    let deliver = deliver_of(s, Slot::Session, &text, !attachments.is_empty());
    let computer_ids = if matches!(&deliver, Deliver::Prompt(_)) {
        match resolve_prompt_computers(s, Slot::Session, &text) {
            Ok(ids) => ids,
            Err(reason) => {
                s.toast_error(
                    tr_ref(s.cfg.general.language, "Computer unavailable"),
                    Some(reason),
                );
                return;
            }
        }
    } else {
        Vec::new()
    };
    s.record_slot_prompt_history(Slot::Session, Some(&asid));
    super::fx::trigger_send_burst();
    let session_agent = s
        .session_by_id(&asid)
        .map(|i| i.agent_id.as_str())
        .unwrap_or(s.start_agent.as_str());
    let delivery = busy.then_some(if queue {
        super::echo::BusyDelivery::Queue
    } else {
        super::echo::default_busy_delivery(session_agent)
    });
    // Omit `delivery` on normal sends so every integrated agent follows its own
    // native mid-turn behavior (Steer on Codex/Claude/Antigravity/OpenCode/Pi/DeepSeek,
    // head-of-inbox next-turn on single-turn ACP, and Queue on T3); only send `"queue"`
    // when explicitly requested via the Queue shortcut.
    let wire_delivery = (busy && queue).then(|| super::echo::BusyDelivery::Queue.wire());
    let skill_args = match &deliver {
        Deliver::Skill { args, .. } if !args.is_empty() => Some(args.clone()),
        _ => None,
    };
    let handoff = matches!(&deliver, Deliver::Prompt(_))
        .then(|| extract_handoff_target(s, Slot::Session))
        .flatten();
    let token = s.token(Slot::Session);
    if !matches!(&deliver, Deliver::Prompt(_)) {
        s.pending_submit_detail = Some((token, text.clone(), skill_args));
    }
    s.status = if handoff.is_some() {
        tr_ref(s.cfg.general.language, "Handing off…").into()
    } else {
        "Sending…".into()
    };
    s.clear_session_prompt_suggestion(&asid);
    // A prompt shows in the timeline at once and leaves the draft; a queued
    // one is its inbox item in the queue strip, as before.
    if let Deliver::Prompt(words) = &deliver {
        let staged = std::mem::take(&mut s.staged);
        for file in &staged {
            if let Some(id) = file.draft_token {
                s.pending_image_previews.remove(&id);
            }
        }
        s.echo_sent(&asid, token, words.clone(), &staged, delivery);
        s.draft = fresh("");
        s.mention_file_tokens.clear();
        // Keep the recoverable shared draft until this submission is accepted.
        // Subsequent edits, including deliberate deletion, persist normally.
    }
    let computer_ids = prompt_wire_computer_ids(s, Slot::Session, computer_ids);
    if let Some((target, handoff_text)) = handoff {
        s.send(Command::Compose(ComposeCommand::Handoff {
            token,
            source: AgentSessionId(asid),
            target,
            text: handoff_text,
            attachments,
            computer_ids,
            delivery: wire_delivery,
        }));
        return;
    }
    // A Shepherd session leaves routing to the gateway: a requirement of an
    // unfinished run, new work, or an ordinary prompt.
    let gateway_mao = is_mao_session
        && matches!(&deliver, Deliver::Prompt(_))
        && super::orchestration::submit_shepherd_message(
            s,
            &asid,
            super::orchestration::ShepherdMessage::new(
                token,
                text.clone(),
                attachments.clone(),
                computer_ids.clone(),
                wire_delivery.clone(),
            ),
            busy,
        );
    if !gateway_mao {
        s.send(Command::Compose(ComposeCommand::Submit {
            token,
            target: Target::Session(AgentSessionId(asid)),
            deliver,
            attachments,
            computer_ids,
            delivery: wire_delivery,
            auto_approve: false,
        }));
    }
}

fn draft_caret(edit: &TextEdit) -> usize {
    edit.range().1
}

fn mention_search_target(s: &UiState, slot: Slot) -> Option<(String, String)> {
    match slot {
        Slot::Session => {
            let info = s.current()?;
            Some((
                info.agent_id.clone(),
                info.directory.clone().unwrap_or_default(),
            ))
        }
        Slot::Start => {
            if s.start_agent.is_empty() {
                return None;
            }
            let directory = {
                let typed = s.start_cwd.text.trim();
                if typed.is_empty() {
                    s.start_default_directory(&s.start_agent)
                        .display()
                        .to_string()
                } else {
                    typed.to_string()
                }
            };
            Some((s.start_agent.clone(), directory))
        }
    }
}

/// Active category tab inside the `@` mention popup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MentionTab {
    #[default]
    Agents,
    Bots,
    Sessions,
    Computers,
    Files,
}

/// Configured and enabled agents offered for `@agent` handoff, including
/// agents whose quota is currently at `0%` (their quota indicator is shown
/// inline so the user can see why or switch models), excluding only uninstalled,
/// disabled, or explicitly picker-hidden agents.
fn mention_agents(
    s: &UiState,
    current_agent: &str,
) -> Vec<muqun_gateway::platform::discovery::AgentDiscoveryInfo> {
    let mut usable: Vec<_> = super::agents::by_standing(&s.agents)
        .into_iter()
        .filter(|(a, st)| {
            a.enabled
                && !matches!(
                    *st,
                    super::agents::Standing::Disabled | super::agents::Standing::NotInstalled
                )
                && !s.is_agent_hidden_in_picker(a)
        })
        .map(|(a, _)| a)
        .collect();
    let used = |id: &str| s.sessions.iter().filter(|i| i.agent_id == id).count();
    usable.sort_by_key(|a| {
        (
            usize::from(a.id.eq_ignore_ascii_case(current_agent)),
            usize::from(super::agents::Standing::of(a) != super::agents::Standing::Usable),
            std::cmp::Reverse(used(&a.id)),
        )
    });
    usable
}

/// Named Bots listed for the computer this composer sends to.
fn mention_bots(s: &UiState, slot: Slot) -> Vec<super::orchestration::bots::MaoBot> {
    let computer = match slot {
        Slot::Session => s.active_session_computer(),
        Slot::Start => s.current_computer().to_owned(),
    };
    super::orchestration::bots::listed(s, &computer).to_vec()
}

/// Extract all named Bots `@`-mentioned in the draft (in mention order,
/// de-duplicated by `bot.id`), along with the prompt text with all Bot
/// mentions cleanly stripped. Supports mentioning multiple Bots in one turn.
pub(super) fn extract_bot_messages(
    s: &UiState,
    slot: Slot,
) -> Option<(Vec<super::orchestration::bots::MaoBot>, String)> {
    let draft = draft_of(s, slot);
    let bots = mention_bots(s, slot);
    if bots.is_empty() {
        return None;
    }
    let mut matched: Vec<(std::ops::Range<usize>, super::orchestration::bots::MaoBot)> = Vec::new();
    for (range, id) in draft.pills() {
        if let Some(bot_id) = id.strip_prefix("bot:") {
            if let Some(bot) = bots.iter().find(|bot| bot.id == bot_id) {
                matched.push((range, bot.clone()));
            }
        }
    }
    let tokens: Vec<_> = bots
        .iter()
        .map(|bot| crate::model::composer_mentions::MentionToken {
            text: format!("@{}", bot.name),
            kind: crate::model::composer_mentions::MentionKind::Bot,
        })
        .collect();
    for range in crate::model::composer_mentions::mention_ranges(&draft.text, &tokens) {
        let overlaps = matched
            .iter()
            .any(|(r, _)| range.start < r.end && r.start < range.end);
        if overlaps {
            continue;
        }
        let label = &draft.text[range.start..range.end];
        if let Some(bot) = bots.iter().find(|bot| format!("@{}", bot.name) == label) {
            matched.push((range.start..range.end, bot.clone()));
        }
    }
    if matched.is_empty() {
        return None;
    }
    matched.sort_by_key(|(r, _)| r.start);
    let mut cleaned = draft.text.clone();
    for (range, _) in matched.iter().rev() {
        cleaned = strip_range_clean(&cleaned, range.clone());
    }
    let mut unique_bots: Vec<super::orchestration::bots::MaoBot> = Vec::new();
    for (_, bot) in matched {
        if !unique_bots.iter().any(|b| b.id == bot.id) {
            unique_bots.push(bot);
        }
    }
    Some((unique_bots, cleaned))
}

/// Dispatch `text` to one or more `@`-mentioned named Bots via the gateway's
/// persistent Bot home runtime. In an active session (`Slot::Session`), UI
/// focus stays in the current session and each Bot reports its completion back
/// into that session via `NoticeTarget::Session`.
pub(super) fn send_bot_messages(
    s: &mut UiState,
    slot: Slot,
    bots: &[super::orchestration::bots::MaoBot],
    text: String,
) {
    if bots.is_empty() {
        return;
    }
    let computer = match slot {
        Slot::Session => s.active_session_computer(),
        Slot::Start => crate::config::normalize_active_computer(s.current_computer()),
    };
    if super::orchestration::gateway_lacks_bot_sessions(s, &computer) {
        let lang = s.cfg.general.language;
        s.toast_error(
            tr_ref(lang, "Gateway update required"),
            Some(super::copy::tr(
                lang,
                "Update this computer's Gateway to use @Bot resident sessions.",
            )),
        );
        return;
    }
    let attachments: Vec<String> = staged_of(s, slot).iter().map(|f| f.path.clone()).collect();
    let raw_clean_text = text.clone();
    let wire_text = if text.trim().is_empty() && attachments.is_empty() {
        "Continue working from the previous session context.".to_owned()
    } else {
        text
    };
    let computer_ids = match resolve_prompt_computers(s, slot, &wire_text) {
        Ok(ids) => ids,
        Err(reason) => {
            s.toast_error(
                tr_ref(s.cfg.general.language, "Computer unavailable"),
                Some(reason),
            );
            return;
        }
    };
    let source_asid = match slot {
        Slot::Session => s.selected.clone(),
        Slot::Start => None,
    };
    let session_cwd = (slot == Slot::Session)
        .then(|| mention_search_target(s, slot).map(|(_, dir)| dir))
        .flatten();
    let explicit_start_cwd = (slot == Slot::Start)
        .then(|| s.start_cwd.text.trim())
        .filter(|typed| !typed.is_empty())
        .map(str::to_owned);

    let original_draft = if slot == Slot::Start {
        std::mem::replace(&mut s.start_draft, fresh(""))
    } else {
        std::mem::replace(&mut s.draft, fresh(""))
    };
    let staged = std::mem::take(staged_of_mut(s, slot));
    let mut pending_image_previews = std::collections::HashMap::new();
    for file in &staged {
        if let Some(id) = file.draft_token {
            if let Some(path) = s.pending_image_previews.remove(&id) {
                pending_image_previews.insert(id, path);
            }
        }
    }
    let mention_file_tokens = std::mem::take(&mut s.mention_file_tokens);
    let batch_id = super::orchestration::bots::begin_dispatch_batch(
        s,
        super::orchestration::bots::PendingBotDispatchBatch {
            slot,
            computer: computer.clone(),
            source_asid: source_asid.clone(),
            clean_text: raw_clean_text,
            original_draft,
            staged,
            pending_image_previews,
            mention_file_tokens,
            total: bots.len(),
            remaining: bots.len(),
            failed_bots: Vec::new(),
        },
    );

    let names: Vec<String> = bots.iter().map(|b| format!("@{}", b.name)).collect();
    s.status = super::copy::tr(s.cfg.general.language, "Assigning to {bots}…")
        .replace("{bots}", &names.join(", "));
    for (idx, bot) in bots.iter().enumerate() {
        let bot_cwd = match slot {
            Slot::Session => session_cwd.clone(),
            Slot::Start => Some(explicit_start_cwd.clone().unwrap_or_else(|| {
                s.start_default_directory(&bot.spec.agent)
                    .display()
                    .to_string()
            })),
        };
        super::orchestration::bots::dispatch_to_bot(
            s,
            &computer,
            bot,
            wire_text.clone(),
            source_asid.clone(),
            bot_cwd,
            attachments.clone(),
            computer_ids.clone(),
            slot == Slot::Start && idx == 0,
            Some(batch_id),
        );
    }
    // Keep the recoverable persisted draft until the dispatch batch succeeds;
    // on failure `bots::on_answer` restores the draft and staged attachments.
}

fn session_mention_label(info: &muqun_gateway::agents::AgentSessionInfo) -> String {
    let raw = super::title_of(info);
    let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let base = if compact.is_empty() {
        info.asid.0.chars().take(12).collect::<String>()
    } else {
        compact
    };
    if base.chars().count() <= 28 {
        base
    } else {
        let mut clipped: String = base.chars().take(27).collect();
        clipped.push('…');
        clipped
    }
}

fn strip_range_clean(text: &str, range: std::ops::Range<usize>) -> String {
    let before = text.get(..range.start).unwrap_or("").trim_end();
    let after = text.get(range.end..).unwrap_or("").trim_start();
    match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (true, false) => after.to_owned(),
        (false, true) => before.to_owned(),
        (false, false) => format!("{before} {after}"),
    }
}

/// Resolve a recipient using the same pills and typed tokens in either composer.
pub(super) fn extract_handoff_target(
    s: &UiState,
    slot: Slot,
) -> Option<(crate::hub::HandoffTarget, String)> {
    const DEFAULT_HANDOFF_PROMPT: &str = "Continue working from the previous session context.";
    let draft = draft_of(s, slot);
    let source_asid = if slot == Slot::Session {
        s.selected.as_deref().unwrap_or("")
    } else {
        ""
    };
    let target = mention_search_target(s, slot);
    let current_agent = target
        .as_ref()
        .map(|(agent, _)| agent.as_str())
        .unwrap_or("");
    let current_dir = target.as_ref().map(|(_, dir)| dir.clone());

    for (range, id) in draft.pills() {
        if let Some(target_asid) = id.strip_prefix("session:") {
            if !target_asid.is_empty() && target_asid != source_asid {
                let cleaned = strip_range_clean(&draft.text, range);
                let prompt = if cleaned.is_empty() {
                    DEFAULT_HANDOFF_PROMPT.to_owned()
                } else {
                    cleaned
                };
                return Some((
                    crate::hub::HandoffTarget::Session(AgentSessionId(target_asid.to_owned())),
                    prompt,
                ));
            }
        }
        if let Some(agent_id) = id.strip_prefix("agent:") {
            if !agent_id.is_empty() {
                let cleaned = strip_range_clean(&draft.text, range);
                let prompt = if cleaned.is_empty() {
                    DEFAULT_HANDOFF_PROMPT.to_owned()
                } else {
                    cleaned
                };
                return Some((
                    crate::hub::HandoffTarget::Agent {
                        agent_id: agent_id.to_owned(),
                        directory: current_dir,
                        model: None,
                    },
                    prompt,
                ));
            }
        }
    }

    // Also support submitting right after typing `@<agent>` without clicking the popup.
    let agent_tokens: Vec<_> = mention_agents(s, current_agent)
        .into_iter()
        .map(|a| crate::model::composer_mentions::MentionToken {
            text: format!("@{}", a.id),
            kind: crate::model::composer_mentions::MentionKind::Agent,
        })
        .collect();
    let ranges = crate::model::composer_mentions::mention_ranges(&draft.text, &agent_tokens);
    if let Some(first) = ranges.first() {
        let agent_id = draft.text[first.start..first.end]
            .trim_start_matches('@')
            .to_owned();
        let cleaned = strip_range_clean(&draft.text, first.start..first.end);
        let prompt = if cleaned.is_empty() {
            DEFAULT_HANDOFF_PROMPT.to_owned()
        } else {
            cleaned
        };
        return Some((
            crate::hub::HandoffTarget::Agent {
                agent_id,
                directory: current_dir,
                model: None,
            },
            prompt,
        ));
    }
    None
}

fn mention_tokens(s: &UiState, slot: Slot) -> Vec<crate::model::composer_mentions::MentionToken> {
    use crate::model::composer_mentions::{MentionKind, MentionToken};
    let mut tokens: Vec<_> = mention_computers(s, slot)
        .into_iter()
        .map(|p| MentionToken {
            text: format!("@{}", p.name),
            kind: MentionKind::Computer,
        })
        .collect();
    {
        let target = mention_search_target(s, slot);
        let current_agent = target
            .as_ref()
            .map(|(agent, _)| agent.as_str())
            .unwrap_or("");
        let peer_names: std::collections::HashSet<String> =
            tokens.iter().map(|t| t.text.to_ascii_lowercase()).collect();
        for ag in mention_agents(s, current_agent) {
            let text = format!("@{}", ag.id);
            if !peer_names.contains(&text.to_ascii_lowercase()) {
                tokens.push(MentionToken {
                    text,
                    kind: MentionKind::Agent,
                });
            }
        }
        for bot in mention_bots(s, slot) {
            let text = format!("@{}", bot.name);
            if !peer_names.contains(&text.to_ascii_lowercase()) {
                tokens.push(MentionToken {
                    text,
                    kind: MentionKind::Bot,
                });
            }
        }
    }
    tokens.extend(s.mention_file_tokens.iter().map(|path| MentionToken {
        text: path.clone(),
        kind: MentionKind::File,
    }));
    tokens
}

/// Turn standing `@name` / file-path tokens into pills so they highlight and
/// backspace as one chip (Rune `Mark::Pill`).
///
/// Computer tokens that end right at the active caret without trailing whitespace
/// stay plain text so typing a longer prefix (e.g. `@mac` on the way to `@mac-mini`)
/// is never locked into a pill prematurely.
pub(super) fn ensure_mention_pills(s: &mut UiState, slot: Slot) {
    use crate::model::composer_mentions::{mention_ranges, MentionKind};
    let tokens = mention_tokens(s, slot);
    let draft = draft_of(s, slot);
    let text = draft.text.clone();
    let caret = draft_caret(draft);
    let ranges = mention_ranges(&text, &tokens);
    if ranges.is_empty() {
        return;
    }
    let covered: Vec<(usize, usize)> = draft.pills().map(|(r, _)| (r.start, r.end)).collect();
    // Right-to-left so earlier offsets stay valid.
    for range in ranges.into_iter().rev() {
        if covered
            .iter()
            .any(|&(a, b)| a <= range.start && range.end <= b)
        {
            continue;
        }
        if matches!(
            range.kind,
            MentionKind::Computer | MentionKind::Agent | MentionKind::Bot
        ) && range.end == caret
            && !text
                .get(range.end..)
                .is_some_and(|tail| tail.starts_with(char::is_whitespace))
        {
            continue;
        }
        let label = text[range.start..range.end].to_string();
        let id = match range.kind {
            MentionKind::Agent => format!("agent:{}", label.trim_start_matches('@')),
            MentionKind::Bot => {
                let name = label.trim_start_matches('@');
                mention_bots(s, slot)
                    .into_iter()
                    .find(|bot| bot.name == name)
                    .map(|bot| format!("bot:{}", bot.id))
                    .unwrap_or_else(|| format!("bot:{name}"))
            }
            MentionKind::Computer => format!("computer:{}", label.trim_start_matches('@')),
            MentionKind::File => format!("file:{label}"),
        };
        draft_of_mut(s, slot).replace_with_pill(range.start..range.end, id, &label);
    }
}

pub(super) fn on_draft_change(s: &mut UiState, slot: Slot) {
    if slot == Slot::Session {
        s.shared_draft_edited();
    }
    s.pending_staged_send = None;
    s.commit_prompt_history_recall(slot);
    use crate::model::composer_mentions::{delete_mention_atomically, mention_ranges};

    let prev = s.draft_snap.clone();
    let prev_caret = s.draft_snap_caret;
    let next = draft_of(s, slot).text.clone();

    // App atomic backspace for typed mentions that are not yet pills.
    if !prev.is_empty() {
        let ranges = mention_ranges(&prev, &mention_tokens(s, slot));
        if let Some((_text, at)) = delete_mention_atomically(&prev, &next, &ranges, prev_caret) {
            let draft = draft_of_mut(s, slot);
            let end = draft_caret(draft).max(at);
            draft.set_selection(at, end);
            draft.insert("");
            draft.set_caret(at);
        }
    }

    let live: Vec<String> = draft_of(s, slot)
        .pills()
        .map(|(_, id)| id.to_owned())
        .collect();
    staged_of_mut(s, slot).retain(|file| {
        file.draft_token
            .is_none_or(|id| live.contains(&format!("image:{id}")))
    });
    let draft_ref = &s.draft;
    let start_ref = &s.start_draft;
    let tiles_ref = &s.tiles;
    s.pending_image_previews.retain(|&id, _| {
        has_image_pill(draft_ref, id)
            || has_image_pill(start_ref, id)
            || tiles_ref.iter().any(|t| has_image_pill(&t.slot.draft, id))
    });
    sync_composer_images(s, slot, None);
    if draft_of(s, slot).text.is_empty() {
        s.mention_file_tokens.clear();
    }
    ensure_mention_pills(s, slot);
    s.persist_draft(slot);

    let snap_text = draft_of(s, slot).text.clone();
    if prev != snap_text {
        super::fx::trigger_typing_pulse();
    }
    let snap_caret = draft_caret(draft_of(s, slot));
    s.draft_snap = snap_text;
    s.draft_snap_caret = snap_caret;

    // Forget an Esc dismissal once the trigger it belonged to is gone.
    if let Some(at) = s.popup_dismissed_at {
        use crate::model::composer_popup::{find_file_mention_trigger, scan_query, TriggerAnchor};
        let text = &draft_of(s, slot).text;
        let caret = draft_caret(draft_of(s, slot));
        let still = scan_query(text, caret, '/', TriggerAnchor::Start)
            .is_some_and(|q| q.start == at)
            || scan_query(text, caret, '$', TriggerAnchor::Start).is_some_and(|q| q.start == at)
            || find_file_mention_trigger(text, caret).is_some_and(|q| q.start == at);
        if !still {
            s.popup_dismissed_at = None;
        }
    }
    sync_mention_file_search(s, slot);
}

fn reset_mention_tab_filters(s: &mut UiState) {
    if !s.mention_session_search.text.is_empty() {
        s.mention_session_search = TextEdit::new("");
    }
    s.mention_session_page = 0;
    if !s.mention_file_search.text.is_empty() {
        s.mention_file_search = TextEdit::new("");
    }
    s.mention_file_page = 0;
}

fn sync_mention_file_search(s: &mut UiState, slot: Slot) {
    s.mention_file_page = 0;
    sync_mention_file_search_page(s, slot, false);
}

fn sync_mention_file_search_page(s: &mut UiState, slot: Slot, immediate: bool) {
    let caret = draft_caret(draft_of(s, slot));
    let Some(trigger_term) =
        crate::model::composer_popup::find_file_mention_trigger(&draft_of(s, slot).text, caret)
            .map(|q| q.term)
    else {
        s.file_search_generation = s.file_search_generation.wrapping_add(1);
        s.file_hits.clear();
        reset_mention_tab_filters(s);
        return;
    };
    if !can_mention_files(s, slot) {
        s.file_search_generation = s.file_search_generation.wrapping_add(1);
        s.file_hits.clear();
        return;
    }
    let Some((agent, directory)) = mention_search_target(s, slot) else {
        // No folder to search: no stale hits from another one.
        s.file_search_generation = s.file_search_generation.wrapping_add(1);
        s.file_hits.clear();
        return;
    };
    let custom = s.mention_file_search.text.trim();
    let query = if custom.is_empty() {
        trigger_term
    } else {
        custom.to_owned()
    };
    let offset = s.mention_file_page * MENTION_PAGE_SIZE;
    let limit = MENTION_PAGE_SIZE + 1;
    s.file_search_generation = s.file_search_generation.wrapping_add(1);
    let generation = s.file_search_generation;
    let computer = match slot {
        Slot::Session => Some(s.active_session_computer()),
        Slot::Start => Some(s.current_computer().to_owned()),
    };
    s.send(Command::Compose(ComposeCommand::FindFiles {
        generation,
        agent,
        directory,
        query,
        offset,
        limit,
        immediate,
        computer,
    }));
}

enum PickKind {
    Plain,
    Agent(String),
    Bot(String),
    Session(String),
    Computer,
    File,
}

/// Apply a popup pick into the draft (App `insertComposerPick` / `insertFileMention`).
fn apply_pick(
    s: &mut UiState,
    slot: Slot,
    query: &crate::model::composer_popup::PopupQuery,
    insert: &str,
    kind: PickKind,
) {
    let draft = draft_of_mut(s, slot);
    let tail_ws = draft
        .text
        .get(query.end..)
        .is_some_and(|t| t.starts_with([' ', '\t']));
    draft.set_selection(query.start, query.end);
    match kind {
        PickKind::Agent(agent_id) => {
            draft.insert_pill(format!("agent:{agent_id}"), insert);
            if !tail_ws {
                draft.insert(" ");
            }
        }
        PickKind::Bot(bot_id) => {
            draft.insert_pill(format!("bot:{bot_id}"), insert);
            if !tail_ws {
                draft.insert(" ");
            }
        }
        PickKind::Session(asid) => {
            draft.insert_pill(format!("session:{asid}"), insert);
            if !tail_ws {
                draft.insert(" ");
            }
        }
        PickKind::Computer => {
            let name = insert.trim_start_matches('@');
            draft.insert_pill(format!("computer:{name}"), insert);
            if !tail_ws {
                draft.insert(" ");
            }
        }
        PickKind::File => {
            draft.insert_pill(format!("file:{insert}"), insert);
            if !tail_ws {
                draft.insert(" ");
            }
            if !s.mention_file_tokens.iter().any(|p| p == insert) {
                s.mention_file_tokens.push(insert.to_string());
            }
        }
        PickKind::Plain => {
            let text = if tail_ws {
                insert.to_string()
            } else {
                format!("{insert} ")
            };
            draft.insert(&text);
        }
    }
    if tail_ws {
        let draft = draft_of_mut(s, slot);
        let at = draft_caret(draft);
        if let Some(ch) = draft.text.get(at..).and_then(|t| t.chars().next()) {
            draft.set_caret(at + ch.len_utf8());
        }
    }
    s.file_search_generation = s.file_search_generation.wrapping_add(1);
    s.file_hits.clear();
    s.popup_dismissed_at = None;
    s.draft_snap = draft_of(s, slot).text.clone();
    s.draft_snap_caret = draft_caret(draft_of(s, slot));
    s.persist_draft(slot);
}

/// Pull a queued prompt and its uploaded attachments back into the draft.
pub(super) fn edit_queued(s: &mut UiState, id: &str, text: String) {
    s.menu = None;
    let Some(asid) = s.selected.clone() else {
        return;
    };
    let Some(item) = s.queue.iter().find(|q| q.id == id).cloned() else {
        return;
    };
    s.draft = fresh(text);
    let mut image_number = 0;
    let mut prepend_at = 0;
    for file in item.files {
        let token = file.image.then(|| {
            image_number += 1;
            let token = s.next_token;
            s.next_token += 1;
            let label = format!("[Image #{image_number}]");
            let existing = s.draft.text.find(&label);
            if let Some(at) = existing {
                s.draft.set_selection(at, at + label.len());
            } else {
                s.draft.set_caret(prepend_at);
            }
            s.draft.insert_pill(format!("image:{token}"), &label);
            if existing.is_none() {
                s.draft.insert(" ");
                prepend_at = s.draft.range().1;
            }
            token
        });
        if !s.staged.iter().any(|f| f.path == file.path) {
            s.staged.push(crate::model::compose::StagedFile {
                draft_token: token,
                path: file.path,
                name: file.name,
                image: file.image,
                size: 0,
            });
        } else if let Some(staged) = s.staged.iter_mut().find(|f| f.path == file.path) {
            staged.draft_token = token;
        }
    }
    s.forget_queue_echo(&asid, id);
    s.queue.retain(|q| q.id != id);
    s.send(Command::Compose(ComposeCommand::InboxCancel {
        asid: AgentSessionId(asid),
        item: id.to_string(),
    }));
    sync_composer_images(s, Slot::Session, None);
    s.draft.set_caret(s.draft.text.len());
    s.persist_draft(Slot::Session);
}

fn cancel_queued(s: &mut UiState, id: &str) {
    s.menu = None;
    let Some(asid) = s.selected.clone() else {
        return;
    };
    s.forget_queue_echo(&asid, id);
    s.queue.retain(|q| q.id != id);
    s.send(Command::Compose(ComposeCommand::InboxCancel {
        asid: AgentSessionId(asid),
        item: id.to_string(),
    }));
}

fn toggle_queued_steer(s: &mut UiState, id: &str, steer: bool) {
    s.menu = None;
    let Some(asid) = s.selected.clone() else {
        return;
    };
    if let Some(item) = s.queue.iter_mut().find(|q| q.id == id) {
        item.steer = steer;
    }
    s.send(Command::Compose(ComposeCommand::InboxDelivery {
        asid: AgentSessionId(asid),
        item: id.to_string(),
        steer,
    }));
}

fn chip_thumb(k: &Kit, images: Option<&ImageCache>, path: &str, key: &str) -> El {
    if let Some(images) = images {
        let image = super::parts::images::picture_file(images, Path::new(path));
        return el()
            .pixels_fit(image.pixels(), SurfaceFit::Fill)
            .key(key.to_string())
            .w(CHIP_THUMB_W)
            .h(CHIP_THUMB_H)
            .radius(k.radius.sm)
            .clip_rounded(k.radius.sm);
    }
    el().key(key.to_string())
        .w(CHIP_THUMB_W)
        .h(CHIP_THUMB_H)
        .radius(k.radius.sm)
        .fill(k.c.layer_02)
}

/// Thumbnails for queued image attachments (composer chips and the activity panel),
/// supporting both local files and cross-computer fetched gateway media.
pub(super) fn queued_file_thumbs(
    s: &UiState,
    k: &Kit,
    prefix: &str,
    files: &[&crate::model::compose::QueuedFile],
) -> Option<El> {
    if files.is_empty() {
        return None;
    }
    let computer = if s.mode == super::Mode::Session {
        s.active_session_computer()
    } else {
        s.current_computer().to_owned()
    };
    let remote = UiState::is_remote_computer_id(&computer);
    let mut row = row().key(format!("{prefix}-thumbs")).gap(4.0).center_y();
    for (i, file) in files.iter().take(4).enumerate() {
        if let Some(resolved) = crate::model::media::resolve_queued_image(&computer, remote, file) {
            let thumb = chip_thumb(
                k,
                s.images.as_ref(),
                &resolved.to_string_lossy(),
                &format!("{prefix}-thumb-{i}"),
            );
            let label = if !file.name.is_empty() {
                file.name.as_str()
            } else {
                "image"
            };
            row = row.child(openable_picture(
                k,
                thumb,
                format!("{prefix}-preview-{i}"),
                label,
                &resolved,
            ));
        } else {
            row = row.child(
                col()
                    .key(format!("{prefix}-thumb-pending-{i}"))
                    .w(CHIP_THUMB_W)
                    .h(CHIP_THUMB_H)
                    .center()
                    .radius(k.radius.sm)
                    .fill(k.c.layer_02)
                    .border(1.0, k.c.border_weak)
                    .child(
                        rune::icon(&rune_kit::glyphs::FILE_IMAGE, 12.0)
                            .color(k.c.icon_muted)
                            .a11y_hidden(),
                    ),
            );
        }
    }
    if files.len() > 4 {
        row = row.child(
            Badge::new(format!("+{}", files.len() - 4))
                .variant(BadgeVariant::Subtle)
                .build(k),
        );
    }
    Some(row)
}

/// Thumbnails for queued image attachments from local/echo paths.
pub(super) fn queue_thumbs(s: &UiState, k: &Kit, prefix: &str, paths: &[&str]) -> Option<El> {
    image_thumbs(s, k, prefix, paths)
}

fn openable_picture(k: &Kit, face: El, key: String, label: &str, path: &Path) -> El {
    let path = path.to_owned();
    k.interactive(face)
        .key(key)
        .label(label.to_string())
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut UiState| s.open_attachment_image(&path))
}

fn image_thumbs(s: &UiState, k: &Kit, prefix: &str, paths: &[&str]) -> Option<El> {
    if paths.is_empty() {
        return None;
    }
    let comp = if s.mode == super::Mode::Session {
        s.active_session_computer()
    } else {
        s.current_computer().to_owned()
    };
    let mut row = row().key(format!("{prefix}-thumbs")).gap(4.0).center_y();
    for (i, path) in paths.iter().take(4).enumerate() {
        let cached = crate::model::media::cached_upload(&comp, path);
        let path = cached.as_deref().unwrap_or_else(|| Path::new(path));
        let thumb = chip_thumb(
            k,
            s.images.as_ref(),
            &path.to_string_lossy(),
            &format!("{prefix}-thumb-{i}"),
        );
        let label = path.file_name().unwrap_or_default().to_string_lossy();
        row = row.child(openable_picture(
            k,
            thumb,
            format!("{prefix}-preview-{i}"),
            &label,
            path,
        ));
    }
    if paths.len() > 4 {
        row = row.child(
            Badge::new(format!("+{}", paths.len() - 4))
                .variant(BadgeVariant::Subtle)
                .build(k),
        );
    }
    Some(row)
}

fn staged_chip(
    s: &UiState,
    k: &Kit,
    i: usize,
    image_num: Option<usize>,
    file: &crate::model::compose::StagedFile,
    parked: Option<usize>,
) -> El {
    let language = s.cfg.general.language;
    let comp = match parked {
        Some(idx) => s.tile_computer(idx),
        None if s.mode == super::Mode::Session => s.active_session_computer(),
        None => s.current_computer().to_owned(),
    };
    let preview_path = if file.image {
        resolve_staged_preview(&comp, &file.path).or_else(|| {
            file.draft_token
                .and_then(|id| s.pending_image_previews.get(&id).cloned())
        })
    } else {
        None
    };
    let lead = if let Some(ref preview_path) = preview_path {
        chip_thumb(
            k,
            s.images.as_ref(),
            &preview_path.to_string_lossy(),
            &format!("staged-thumb-{i}"),
        )
    } else {
        rune::icon(&rune_kit::glyphs::FILE, 14.0)
            .color(k.c.icon_muted)
            .ml(4.0)
    };
    let remove = rune_kit::IconButton::new(k.glyph.close)
        .variant(rune_kit::IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .label(format!("{} {}", tr_ref(language, "Remove"), file.name))
        .on_press(move |s: &mut UiState| {
            if let Some(tile_idx) = parked {
                s.focus_tile(tile_idx);
            }
            let slot = if parked.is_some() || s.mode == super::Mode::Session {
                Slot::Session
            } else {
                Slot::Start
            };
            if i < staged_of(s, slot).len() {
                let file = staged_of_mut(s, slot).remove(i);
                if let Some(id) = file.draft_token {
                    s.pending_image_previews.remove(&id);
                    remove_image_pill(draft_of_mut(s, slot), id);
                }
                sync_composer_images(s, slot, None);
                on_draft_change(s, slot);
            }
        })
        .build(k)
        .key(format!("staged-btn-{i}"));
    let mut preview = row().center_y().gap(6.0).child(lead);
    if let Some(n) = image_num {
        preview = preview.child(
            rune::text(format!("#{n}"))
                .font(k.ty.caption())
                .color(k.c.text_accent),
        );
    }
    let label = rune::text(super::timeline::clip(&file.name, 28))
        .font(k.ty.small)
        .color(k.c.text_base);
    let preview = preview.child(label);
    let preview = if let Some(ref preview_path) = preview_path {
        openable_picture(
            k,
            preview,
            format!("staged-preview-{i}"),
            &file.name,
            preview_path,
        )
    } else {
        preview
    };
    row()
        .key(format!("staged-{i}"))
        .h(32.0)
        .pl(4.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.text_base.alpha(0.06))
        .help(file.path.clone())
        .child(preview)
        .child(remove)
}

fn resolve_staged_preview(comp: &str, path: &str) -> Option<PathBuf> {
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::HashMap<(String, String), Option<PathBuf>>> =
            Default::default();
    }
    CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        let key = (comp.to_owned(), path.to_owned());
        if let Some(found) = map.get(&key) {
            return found.clone();
        }
        let resolved = crate::model::media::cached_upload(comp, path).or_else(|| {
            if comp != "local" {
                return None;
            }
            let p = Path::new(path);
            p.is_file().then(|| p.to_path_buf())
        });
        if map.len() >= 256 {
            map.clear();
        }
        if resolved.is_some() || comp == "local" {
            map.insert(key, resolved.clone());
        }
        resolved
    })
}

fn queued_chip(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    asid: &str,
    item: &crate::model::compose::InboxItem,
    parked: Option<usize>,
) -> El {
    let id = item.id.clone();
    let open = parked.is_none() && s.menu == Some(OpenMenu::Queued(id.clone()));
    let language = s.cfg.general.language;
    let label = format!(
        "{} · {}",
        if item.steer {
            tr_ref(language, "Sending next")
        } else {
            tr_ref(language, "Queued")
        },
        item.text.split_whitespace().collect::<Vec<_>>().join(" ")
    );
    let mut menu = Menu::new(format!("queued-{id}"))
        .placement(rune_kit::Placement::TopStart)
        .trigger(
            Button::new(label.clone())
                .label_with(move |font, ink| {
                    row().shrink().min_w(0.0).center_y().child(
                        text(label.clone())
                            .font(font)
                            .color(ink)
                            .truncate()
                            .shrink()
                            .min_w(0.0),
                    )
                })
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Large)
                .expanded(open)
                .on_press({
                    let id = id.clone();
                    move |s: &mut UiState| {
                        if let Some(tile_idx) = parked {
                            s.focus_tile(tile_idx);
                        }
                        s.menu = (!open).then(|| OpenMenu::Queued(id.clone()));
                    }
                })
                .build(k)
                .key(format!("queued-pill-{id}"))
                .h(QUEUED_CHIP_H - 2.0)
                .min_w(0.0)
                .max_w_full()
                .shrink()
                .help(item.text.clone()),
        )
        .open(open)
        .min_width(160.0)
        .on_close(|s: &mut UiState| s.menu = None);
    let (steer_id, next_steer) = (id.clone(), !item.steer);
    menu = menu.item(
        MenuItem::new(if item.steer {
            tr_ref(language, "Keep queued")
        } else {
            tr_ref(language, "Send now")
        })
        .on_select(move |s: &mut UiState| {
            if let Some(tile_idx) = parked {
                s.focus_tile(tile_idx);
            }
            toggle_queued_steer(s, &steer_id, next_steer);
        }),
    );
    let pill = menu.build(k, layer);
    let chip_row = row()
        .key(format!("queued-row-{id}"))
        .matched(format!("queued-row-{id}"))
        .max_w_full()
        .self_start()
        .min_w(0.0)
        .gap(8.0)
        .center_y();
    let queued_images: Vec<&crate::model::compose::QueuedFile> =
        item.files.iter().filter(|f| f.image).collect();
    let thumbs = if !queued_images.is_empty() {
        queued_file_thumbs(s, k, &format!("q-{id}"), &queued_images)
    } else if item.files.is_empty() && !asid.is_empty() {
        let echo_thumbs: Vec<&str> = s
            .queue_echo_images(asid, &id)
            .iter()
            .map(String::as_str)
            .collect();
        queue_thumbs(s, k, &format!("q-{id}"), &echo_thumbs)
    } else {
        None
    };
    let mut content = row()
        .key(format!("queued-content-{id}"))
        .shrink()
        .min_w(0.0)
        .h(QUEUED_CHIP_H)
        .center_y()
        .gap(4.0)
        .pl(if thumbs.is_some() { 8.0 } else { 4.0 })
        .pr(4.0)
        .radius(k.radius.lg)
        .fill(k.c.surface_raised_base)
        .border(1.0, k.c.border_weak);
    if let Some(thumbs) = thumbs {
        content = content.child(thumbs);
    }
    let mut chip_row = chip_row.child(content.child(pill.shrink().min_w(0.0)));
    if !item.steer {
        let send_id = id.clone();
        chip_row = chip_row.child(
            super::art::icon_button(
                s,
                k,
                "chrome.send",
                &SEND,
                ControlSize::Large,
                k.c.icon_muted,
            )
            .label(tr_ref(language, "Send now"))
            .help(tr_ref(language, "Send now"))
            .variant(rune_kit::IconButtonVariant::GhostMuted)
            .on_press(move |s: &mut UiState| {
                if let Some(tile_idx) = parked {
                    s.focus_tile(tile_idx);
                }
                toggle_queued_steer(s, &send_id, true);
            })
            .build(k)
            .key(format!("queued-send-{id}"))
            .size(QUEUED_CHIP_H, QUEUED_CHIP_H)
            .radius(k.radius.lg)
            .fill(k.c.bg_accent.alpha(0.12))
            .border(1.0, k.c.border_active.alpha(0.45)),
        );
    }
    {
        let (edit_id, text) = (id.clone(), item.text.clone());
        chip_row = chip_row.child(
            rune_kit::IconButton::new(&super::parts::glyphs::EDIT_FILE)
                .label(tr_ref(language, "Edit"))
                .help(tr_ref(language, "Edit"))
                .variant(rune_kit::IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Large)
                .on_press(move |s: &mut UiState| {
                    if let Some(tile_idx) = parked {
                        s.focus_tile(tile_idx);
                    }
                    edit_queued(s, &edit_id, text.clone());
                })
                .build(k)
                .key(format!("queued-edit-{id}"))
                .size(QUEUED_CHIP_H, QUEUED_CHIP_H)
                .radius(k.radius.lg)
                .fill(k.c.surface_raised_base)
                .border(1.0, k.c.border_weak),
        );
    }
    let cancel_inline_id = id.clone();
    chip_row.child(
        rune_kit::IconButton::new(k.glyph.close)
            .variant(rune_kit::IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Large)
            .label(tr_ref(language, "Cancel"))
            .on_press(move |s: &mut UiState| {
                if let Some(tile_idx) = parked {
                    s.focus_tile(tile_idx);
                }
                cancel_queued(s, &cancel_inline_id);
            })
            .build(k)
            .key(format!("queued-cancel-{id}"))
            .size(QUEUED_CHIP_H, QUEUED_CHIP_H)
            .radius(k.radius.lg)
            .fill(k.c.surface_raised_base)
            .border(1.0, k.c.border_weak),
    )
}

pub(super) fn chips(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    if s.mode == super::Mode::Home {
        let visible = |file: &crate::model::compose::StagedFile| {
            !file
                .draft_token
                .is_some_and(|id| has_image_pill(&s.start_draft, id))
        };
        if !s.start_staged.iter().any(visible) {
            return None;
        }
        let mut files = row().w_full().gap(6.0).flex_wrap();
        let mut img_idx = 0_usize;
        for (i, file) in s.start_staged.iter().enumerate() {
            let num = file.image.then(|| {
                img_idx += 1;
                img_idx
            });
            if !visible(file) {
                continue;
            }
            files = files.child(staged_chip(s, k, i, num, file, None));
        }
        return Some(col().key("chips").w_full().gap(8.0).child(files));
    }
    session_chips(
        s,
        k,
        layer,
        s.selected.as_deref().unwrap_or_default(),
        &s.staged,
        &s.queue,
        None,
    )
}

pub(super) fn session_chips(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    asid: &str,
    staged: &[crate::model::compose::StagedFile],
    queue: &[crate::model::compose::InboxItem],
    parked: Option<usize>,
) -> Option<El> {
    let draft = parked
        .and_then(|idx| s.tiles.get(idx).map(|tile| &tile.slot.draft))
        .unwrap_or(&s.draft);
    let visible = |file: &crate::model::compose::StagedFile| {
        !file.draft_token.is_some_and(|id| has_image_pill(draft, id))
    };
    let mut sending = s.pending_queue_echoes(asid).peekable();
    if !staged.iter().any(visible) && queue.is_empty() && sending.peek().is_none() {
        return None;
    }
    let look = s.look();
    let mut line = col().key("chips").w_full().gap(8.0);
    for echo in sending {
        let key = format!("pending-queue-{}", echo.token);
        let mut receipt = row()
            .key(key.clone())
            .max_w_full()
            .self_start()
            .min_w(0.0)
            .gap(8.0)
            .px(8.0)
            .py(4.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.surface_raised_base)
            .border(1.0, k.c.border_weak)
            .role("status");
        let paths = echo.images.iter().map(String::as_str).collect::<Vec<_>>();
        if let Some(thumbs) = queue_thumbs(s, k, &key, &paths) {
            receipt = receipt.child(thumbs);
        }
        let label = match (echo.state, echo.delivery) {
            (super::echo::EchoState::Sent, Some(super::echo::BusyDelivery::Queue)) => "Queued:",
            (super::echo::EchoState::Sent, _) => "Sent",
            _ => "Sending…",
        };
        line = line.child(
            receipt.child(
                text(format!(
                    "{} {}",
                    tr_ref(s.cfg.general.language, label),
                    echo.text.split_whitespace().collect::<Vec<_>>().join(" ")
                ))
                .font(k.ty.small)
                .color(k.c.text_muted)
                .truncate()
                .shrink()
                .min_w(0.0)
                .help(echo.text.clone()),
            ),
        );
    }
    if staged.iter().any(visible) {
        let mut files = row().w_full().gap(6.0).flex_wrap();
        let mut img_idx = 0_usize;
        for (i, file) in staged.iter().enumerate() {
            let num = file.image.then(|| {
                img_idx += 1;
                img_idx
            });
            if !visible(file) {
                continue;
            }
            files = files.child(staged_chip(s, k, i, num, file, parked));
        }
        line = line.child(files);
    }
    if !queue.is_empty() {
        let page = s
            .composer_queue_page
            .as_ref()
            .and_then(|id| queue.iter().position(|q| &q.id == id))
            .unwrap_or(queue.len() - 1);
        let mut deck = col().key("queue-deck").w_full().gap(6.0);
        if queue.len() > 1 {
            let next = queue[(page + 1) % queue.len()].id.clone();
            deck = deck.child(
                row()
                    .gap(2.0)
                    .center_y()
                    .child(
                        Button::new(format!(
                            "{} {}/{}",
                            tr_ref(s.cfg.general.language, "Queued:"),
                            page + 1,
                            queue.len()
                        ))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| {
                            if let Some(tile_idx) = parked {
                                s.focus_tile(tile_idx);
                            }
                            s.composer_queue_expanded = !s.composer_queue_expanded;
                        })
                        .build(k)
                        .key("queue-deck-expand"),
                    )
                    .child(
                        super::art::direction_button(
                            s,
                            k,
                            tr_ref(s.cfg.general.language, "Next"),
                            0.0,
                        )
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .help(tr_ref(s.cfg.general.language, "Next"))
                        .on_press(move |s: &mut UiState| {
                            if let Some(tile_idx) = parked {
                                s.focus_tile(tile_idx);
                            }
                            s.composer_queue_page = Some(next.clone());
                        })
                        .build(k)
                        .key("queue-deck-next"),
                    ),
            );
        }
        if s.composer_queue_expanded {
            let mut pages = col().w_full().gap(6.0);
            for item in queue {
                pages = pages.child(look.arrive(queued_chip(s, k, layer, asid, item, parked), 0));
            }
            deck = deck.child(
                col()
                    .w_full()
                    .h((queue.len() as f32 * 44.0).min(220.0))
                    .scroll(rune::ScrollSpec {
                        stick_bottom: false,
                    })
                    .clip_soft(0.0)
                    .child(pages)
                    .scroll_bar(k),
            );
        } else {
            let depth = (queue.len() - 1).min(2);
            let trailing_w = if queue[page].steer { 88.0 } else { 132.0 };
            let mut stack = el().max_w_full().self_start().pt(depth as f32 * 5.0);
            for n in (1..=depth).rev() {
                stack = stack.child(
                    el().key(format!("queue-page-{n}"))
                        .pin(
                            Some(n as f32 * 8.0),
                            Some((depth - n) as f32 * 5.0),
                            Some(trailing_w + n as f32 * 8.0),
                            Some(n as f32 * 5.0),
                        )
                        .radius(k.radius.xl)
                        .fill(k.c.layer_01)
                        .border(1.0, k.c.border_weak)
                        .a11y_hidden(),
                );
            }
            stack =
                stack.child(look.arrive(queued_chip(s, k, layer, asid, &queue[page], parked), 0));
            deck = deck.child(stack);
        }
        line = line.child(deck);
    }
    Some(line)
}

/// A visual indicator bar shown when dragged files are hovering over the composer.
pub fn drop_hint(
    k: &Kit,
    look: &crate::theme::look::Look,
    language: crate::config::Language,
) -> El {
    let accent = k.c.bg_accent;
    let dark = look.dark;
    row()
        .key("composer-drop-hint")
        .w_full()
        .center()
        .gap(8.0)
        .py(6.0)
        .radius(k.radius.xl)
        .fill(accent.alpha(if dark { 0.20 } else { 0.12 }))
        .border(1.0, accent.alpha(0.6))
        .child(rune::icon(&DROP_ICON, 14.0).color(accent))
        .child(
            rune::text(tr_ref(language, "Drop files or images here to attach"))
                .font(k.ty.small_medium)
                .color(accent),
        )
}

// ---- popups -------------------------------------------------------------------------

use crate::model::composer_popup::{
    read_popup, PopupRow, PopupState, Trigger, TriggerAnchor, TriggerItem,
};

fn slash_trigger(s: &UiState, slot: Slot) -> Trigger {
    // `/` is host commands only. Skills live under `$` (App agent-composer).
    let items = if !can_slash_commands(s, slot) {
        Vec::new()
    } else {
        catalog_of(s, slot)
            .map(|view| {
                let mut seen = std::collections::HashSet::new();
                view.catalog
                    .commands
                    .iter()
                    .filter_map(|c| {
                        let name = if c.name.starts_with('/') {
                            c.name.clone()
                        } else {
                            format!("/{}", c.name)
                        };
                        if !seen.insert(name.to_ascii_lowercase()) {
                            return None;
                        }
                        let description = c.description.clone().unwrap_or_default();
                        let hint = if c.template.as_ref().is_some_and(|t| !t.is_empty()) {
                            "…".to_string()
                        } else {
                            String::new()
                        };
                        Some(TriggerItem {
                            search: vec![name.clone(), description.clone()],
                            row: PopupRow {
                                id: format!("c:{}", c.name),
                                label: name.clone(),
                                hint,
                                description,
                                insert: name,
                                disabled: false,
                            },
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    Trigger {
        char: '/',
        anchor: TriggerAnchor::Start,
        items,
        limit: None,
    }
}

fn skill_trigger(s: &UiState, slot: Slot) -> Trigger {
    // Every catalog skill, including ones the slash menu hides.
    let items = if !can_skills(s, slot) {
        Vec::new()
    } else {
        catalog_of(s, slot)
            .map(|view| {
                view.catalog
                    .skills
                    .iter()
                    .map(|k| {
                        let label = format!("${}", k.id);
                        let description = if !k.name.is_empty()
                            && !k.description.is_empty()
                            && !k.name.eq_ignore_ascii_case(&k.id)
                        {
                            format!("{} · {}", k.name, k.description)
                        } else if !k.description.is_empty() {
                            k.description.clone()
                        } else {
                            k.name.clone()
                        };
                        TriggerItem {
                            search: vec![k.id.clone(), k.name.clone(), k.description.clone()],
                            row: PopupRow {
                                id: format!("s:{}", k.id),
                                label,
                                hint: String::new(),
                                description,
                                insert: format!("${}", k.id),
                                disabled: false,
                            },
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    Trigger {
        char: '$',
        anchor: TriggerAnchor::Start,
        items,
        limit: None,
    }
}

struct MentionPageInfo {
    page: usize,
    has_prev: bool,
    has_next: bool,
    summary: String,
}

struct MentionTabGroup {
    tab: MentionTab,
    label: &'static str,
    badge: String,
    rows: Vec<PopupRow>,
    page_info: Option<MentionPageInfo>,
}

struct MentionPopupGroups {
    query: crate::model::composer_popup::PopupQuery,
    tabs: Vec<MentionTabGroup>,
    active_tab: MentionTab,
}

fn empty_notice_row(label: &str) -> PopupRow {
    PopupRow {
        id: "empty:no-match".into(),
        label: label.into(),
        hint: String::new(),
        description: String::new(),
        insert: String::new(),
        disabled: true,
    }
}

fn mention_popup_groups(
    s: &UiState,
    slot: Slot,
) -> Result<MentionPopupGroups, crate::model::composer_popup::ClosedReason> {
    use crate::model::composer_popup::{find_file_mention_trigger, ClosedReason};
    let draft = draft_of(s, slot);
    let caret = draft_caret(draft);
    let Some(query) = find_file_mention_trigger(&draft.text, caret) else {
        return Err(ClosedReason::NoQuery);
    };
    if s.popup_dismissed_at == Some(query.start) {
        return Err(ClosedReason::Dismissed);
    }
    let language = s.cfg.general.language;
    let term = query.term.to_lowercase();
    let mut tabs: Vec<MentionTabGroup> = Vec::with_capacity(5);

    {
        let current_asid = if slot == Slot::Session {
            s.selected.as_deref().unwrap_or("")
        } else {
            ""
        };
        let target = mention_search_target(s, slot);
        let current_agent = target
            .as_ref()
            .map(|(agent, _)| agent.as_str())
            .unwrap_or("");
        let current_dir = target.as_ref().map(|(_, dir)| dir.as_str());

        let agent_rows: Vec<PopupRow> = mention_agents(s, current_agent)
            .into_iter()
            .filter(|a| {
                term.is_empty()
                    || a.id.to_lowercase().contains(&term)
                    || a.name.to_lowercase().contains(&term)
            })
            .map(|a| PopupRow {
                id: format!("a:{}", a.id),
                label: a.name.clone(),
                hint: format!("@{}", a.id),
                description: String::new(),
                insert: format!("@{}", a.id),
                disabled: false,
            })
            .collect();
        if !agent_rows.is_empty() {
            let badge = agent_rows.len().to_string();
            tabs.push(MentionTabGroup {
                tab: MentionTab::Agents,
                label: tr_ref(language, "Agents"),
                badge,
                rows: agent_rows,
                page_info: None,
            });
        }

        let bot_rows: Vec<PopupRow> = mention_bots(s, slot)
            .into_iter()
            .filter(|bot| {
                term.is_empty()
                    || bot.name.to_lowercase().contains(&term)
                    || bot.role.to_lowercase().contains(&term)
                    || bot.spec.agent.to_lowercase().contains(&term)
                    || bot
                        .spec
                        .model
                        .as_deref()
                        .is_some_and(|model| model.to_lowercase().contains(&term))
            })
            .map(|bot| {
                let role = bot
                    .role
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("")
                    .to_string();
                let mut hint = s.agent_name(&bot.spec.agent);
                if let Some(model) = bot.spec.model.as_deref().filter(|m| !m.is_empty()) {
                    hint.push_str(" · ");
                    hint.push_str(model);
                }
                PopupRow {
                    id: format!("b:{}", bot.id),
                    label: bot.name.clone(),
                    hint,
                    description: role,
                    insert: format!("@{}", bot.name),
                    disabled: false,
                }
            })
            .collect();
        if !bot_rows.is_empty() {
            let badge = bot_rows.len().to_string();
            tabs.push(MentionTabGroup {
                tab: MentionTab::Bots,
                label: tr_ref(language, "Bots"),
                badge,
                rows: bot_rows,
                page_info: None,
            });
        }

        let now = super::now_ms();
        let mention_comp = match slot {
            Slot::Session => s.active_session_computer(),
            Slot::Start => s.current_computer().to_owned(),
        };
        let all_candidate_sessions: Vec<_> = s
            .sessions
            .iter()
            .filter(|info| {
                info.asid.0 != current_asid
                    && !info.asid.0.starts_with("new-")
                    && info.parent_id.is_none()
                    && !super::orchestration::bots::is_bot_backing_session(
                        s,
                        &mention_comp,
                        &info.asid.0,
                    )
            })
            .collect();
        let has_any_sessions = !all_candidate_sessions.is_empty();
        let custom_session_q = s.mention_session_search.text.trim().to_lowercase();
        let session_term = if custom_session_q.is_empty() {
            term.as_str()
        } else {
            custom_session_q.as_str()
        };
        let mut sessions: Vec<_> = all_candidate_sessions
            .into_iter()
            .filter(|info| {
                if session_term.is_empty() {
                    return true;
                }
                let title = super::title_of(info).to_lowercase();
                title.contains(session_term)
                    || info.agent_id.to_lowercase().contains(session_term)
                    || info
                        .directory
                        .as_deref()
                        .is_some_and(|d| d.to_lowercase().contains(session_term))
                    || info.asid.0.to_lowercase().starts_with(session_term)
            })
            .collect();
        sessions.sort_by(|a, b| {
            let a_same_dir = current_dir.is_some() && a.directory.as_deref() == current_dir;
            let b_same_dir = current_dir.is_some() && b.directory.as_deref() == current_dir;
            b_same_dir
                .cmp(&a_same_dir)
                .then_with(|| b.updated_ms.cmp(&a.updated_ms))
        });
        let total_sessions = sessions.len();
        let total_pages = total_sessions.div_ceil(MENTION_PAGE_SIZE).max(1);
        let clamped_page = s.mention_session_page.min(total_pages - 1);
        let start = clamped_page * MENTION_PAGE_SIZE;
        let end = (start + MENTION_PAGE_SIZE).min(total_sessions);
        let mut session_rows: Vec<PopupRow> = sessions[start..end]
            .iter()
            .map(|info| {
                let title = super::title_of(info);
                let token_label = session_mention_label(info);
                let folder = info
                    .directory
                    .as_deref()
                    .and_then(|d| std::path::Path::new(d).file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                let age = super::ago(info.updated_ms, now, language);
                let desc = if folder.is_empty() {
                    age
                } else {
                    format!("{folder} · {age}")
                };
                let insert = format!("@{token_label}");
                PopupRow {
                    id: format!("ss:{}|{insert}", info.asid.0),
                    label: title,
                    hint: String::new(),
                    description: desc,
                    insert,
                    disabled: false,
                }
            })
            .collect();
        let keep_open_for_search = !custom_session_q.is_empty() && has_any_sessions;
        if !session_rows.is_empty() || keep_open_for_search {
            if session_rows.is_empty() {
                session_rows.push(empty_notice_row(tr_ref(language, "No matching sessions")));
            }
            let page_info = (total_sessions > MENTION_PAGE_SIZE).then(|| MentionPageInfo {
                page: clamped_page,
                has_prev: clamped_page > 0,
                has_next: end < total_sessions,
                summary: format!("{}–{end} / {total_sessions}", start + 1),
            });
            tabs.push(MentionTabGroup {
                tab: MentionTab::Sessions,
                label: tr_ref(language, "Sessions"),
                badge: total_sessions.to_string(),
                rows: session_rows,
                page_info,
            });
        }
    }

    let mut peers: Vec<_> = mention_computers(s, slot)
        .into_iter()
        .filter(|p| term.is_empty() || p.name.to_lowercase().starts_with(&term))
        .collect();
    peers.sort_by_key(|p| {
        let is_local = matches!(p.server_id.as_str(), "local" | "self");
        match (p.current, is_local, p.reachable) {
            (true, _, _) => 0,
            (false, true, _) => 1,
            (false, false, true) => 2,
            (false, false, false) => 3,
        }
    });
    let peer_rows: Vec<PopupRow> = peers
        .into_iter()
        .map(|p| {
            let detail = if p.current {
                tr_ref(language, "Current")
            } else if p.revoked {
                tr_ref(language, "Link revoked · re-linking…")
            } else if !p.reachable {
                tr_ref(language, "Unreachable")
            } else {
                ""
            };
            PopupRow {
                id: format!("p:{}", p.name),
                label: format!("@{}", p.name),
                hint: String::new(),
                description: detail.into(),
                insert: format!("@{}", p.name),
                disabled: !p.reachable || p.revoked,
            }
        })
        .collect();
    if !peer_rows.is_empty() {
        let badge = peer_rows.len().to_string();
        tabs.push(MentionTabGroup {
            tab: MentionTab::Computers,
            label: tr_ref(language, "Computers"),
            badge,
            rows: peer_rows,
            page_info: None,
        });
    }

    if can_mention_files(s, slot) {
        let has_next = s.file_hits.len() > MENTION_PAGE_SIZE;
        let mut file_rows: Vec<PopupRow> = s
            .file_hits
            .iter()
            .take(MENTION_PAGE_SIZE)
            .map(|h| PopupRow {
                id: format!("f:{}", h.path),
                label: h.name.clone(),
                hint: String::new(),
                description: h.path.clone(),
                insert: h.path.clone(),
                disabled: false,
            })
            .collect();
        let shown = file_rows.len();
        let custom_file_q = !s.mention_file_search.text.trim().is_empty();
        let has_other_tabs = !tabs.is_empty();
        if !file_rows.is_empty() || custom_file_q || s.mention_file_page > 0 || has_other_tabs {
            let offset = s.mention_file_page * MENTION_PAGE_SIZE;
            let badge = if shown == 0 && offset == 0 {
                "0".to_string()
            } else if has_next {
                format!("{}+", offset + shown)
            } else {
                (offset + shown).to_string()
            };
            if file_rows.is_empty() {
                file_rows.push(empty_notice_row(tr_ref(language, "No matching files")));
            }
            let page_info = (s.mention_file_page > 0 || has_next).then(|| MentionPageInfo {
                page: s.mention_file_page,
                has_prev: s.mention_file_page > 0,
                has_next,
                summary: format!(
                    "{}–{}{}",
                    offset + 1,
                    offset + shown.max(1),
                    if has_next { "+" } else { "" }
                ),
            });
            tabs.push(MentionTabGroup {
                tab: MentionTab::Files,
                label: tr_ref(language, "Files"),
                badge,
                rows: file_rows,
                page_info,
            });
        }
    }

    if tabs.is_empty() {
        return Err(ClosedReason::NoMatch);
    }
    let active_tab = if tabs.iter().any(|g| g.tab == s.mention_tab) {
        let requested_has_real_rows = tabs
            .iter()
            .find(|g| g.tab == s.mention_tab)
            .is_some_and(|g| g.rows.iter().any(|r| !r.id.starts_with("empty:")));
        let custom_search_active = match s.mention_tab {
            MentionTab::Sessions => !s.mention_session_search.text.trim().is_empty(),
            MentionTab::Files => {
                !s.mention_file_search.text.trim().is_empty() || s.mention_file_page > 0
            }
            _ => false,
        };
        if requested_has_real_rows || custom_search_active || term.is_empty() {
            s.mention_tab
        } else {
            tabs.iter()
                .find(|g| g.rows.iter().any(|r| !r.id.starts_with("empty:")))
                .map_or(s.mention_tab, |g| g.tab)
        }
    } else {
        tabs[0].tab
    };
    Ok(MentionPopupGroups {
        query,
        tabs,
        active_tab,
    })
}

/// The `@` popup (App `file-mention-panel`): tabbed across Agents, Sessions,
/// Computers, and Files, displaying the active tab's rows.
fn mention_popup(s: &UiState, slot: Slot) -> PopupState {
    match mention_popup_groups(s, slot) {
        Ok(mut groups) => {
            let rows = groups
                .tabs
                .iter_mut()
                .find(|g| g.tab == groups.active_tab)
                .map(|g| std::mem::take(&mut g.rows))
                .unwrap_or_default();
            PopupState::Open {
                query: groups.query,
                rows,
            }
        }
        Err(reason) => PopupState::Closed { reason },
    }
}

/// The popup the draft calls for now: `/` commands, `$` skills or `@`
/// mentions (one at a time), with its key and label.
fn current_popup(s: &UiState, slot: Slot) -> Option<(&'static str, &'static str, PopupState)> {
    let draft = draft_of(s, slot);
    let caret = Some(draft_caret(draft));
    let dismissed = s.popup_dismissed_at;
    let language = s.cfg.general.language;
    let slash = read_popup(&draft.text, caret, &slash_trigger(s, slot), dismissed, true);
    if slash.open() {
        return Some(("slash-popup", tr_ref(language, "Commands"), slash));
    }
    let skills = read_popup(&draft.text, caret, &skill_trigger(s, slot), dismissed, true);
    if skills.open() {
        return Some(("skill-popup", tr_ref(language, "Skills"), skills));
    }
    let mentions = mention_popup(s, slot);
    mentions
        .open()
        .then(|| ("mention-popup", tr_ref(language, "Mentions"), mentions))
}

fn pickable(row: &PopupRow) -> bool {
    !row.disabled && !row.id.starts_with("hdr:") && !row.id.starts_with("empty:")
}

/// The keyboard's row in an open popup: the one it moved to while the
/// query stays the same, else the first that can be picked.
fn active_row(s: &UiState, state: &PopupState) -> Option<usize> {
    let PopupState::Open { query, rows } = state else {
        return None;
    };
    s.popup_active
        .as_ref()
        .filter(|(start, term, at)| {
            *start == query.start && *term == query.term && rows.get(*at).is_some_and(pickable)
        })
        .map(|(_, _, at)| *at)
        .or_else(|| rows.iter().position(pickable))
}

/// Pick row `id` of the open popup into the draft.
fn choose(s: &mut UiState, slot: Slot, query: &crate::model::composer_popup::PopupQuery, id: &str) {
    if id.starts_with("hdr:") || id.starts_with("empty:") {
        return;
    }
    let (insert, kind) = match id.split_once(':') {
        Some(("c", name)) => {
            let insert = if name.starts_with('/') {
                name.to_string()
            } else {
                format!("/{name}")
            };
            (insert, PickKind::Plain)
        }
        Some(("s", id)) => (format!("${id}"), PickKind::Plain),
        Some(("a", agent_id)) => (
            format!("@{agent_id}"),
            PickKind::Agent(agent_id.to_string()),
        ),
        Some(("b", bot_id)) => {
            let Some(bot) = mention_bots(s, slot)
                .into_iter()
                .find(|bot| bot.id == bot_id)
            else {
                return;
            };
            (format!("@{}", bot.name), PickKind::Bot(bot.id))
        }
        Some(("ss", payload)) => {
            let (asid, insert) = payload.split_once('|').unwrap_or((payload, payload));
            (insert.to_string(), PickKind::Session(asid.to_string()))
        }
        Some(("p", name)) => (format!("@{name}"), PickKind::Computer),
        Some(("f", path)) => (path.to_string(), PickKind::File),
        _ => return,
    };
    s.popup_active = None;
    reset_mention_tab_filters(s);
    apply_pick(s, slot, query, &insert, kind);
}

/// The draft field's keys while a popup is open: ↑ ↓ and Tab switch (wrapping, over
/// headers and offline computers), Enter picks, Esc dismisses.
pub(super) fn popup_key(s: &mut UiState, slot: Slot, ev: &rune::KeyEvent) -> bool {
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return false;
    }
    let Some((popup_key_id, _, state)) = current_popup(s, slot) else {
        return false;
    };
    let PopupState::Open { query, rows } = &state else {
        return false;
    };
    let picks: Vec<usize> = (0..rows.len()).filter(|i| pickable(&rows[*i])).collect();
    let at = active_row(s, &state);
    match ev.key {
        rune::Key::Up | rune::Key::Down => {
            if picks.is_empty() {
                return true;
            }
            let here = at
                .and_then(|a| picks.iter().position(|p| *p == a))
                .unwrap_or(0);
            let next = if ev.key == rune::Key::Down {
                (here + 1) % picks.len()
            } else {
                (here + picks.len() - 1) % picks.len()
            };
            s.popup_active = Some((query.start, query.term.clone(), picks[next]));
            true
        }
        rune::Key::Tab => {
            if popup_key_id == "mention-popup" {
                if let Ok(groups) = mention_popup_groups(s, slot) {
                    if groups.tabs.len() > 1 {
                        let idx = groups
                            .tabs
                            .iter()
                            .position(|g| g.tab == groups.active_tab)
                            .unwrap_or(0);
                        let next_idx = if ev.mods.shift {
                            (idx + groups.tabs.len() - 1) % groups.tabs.len()
                        } else {
                            (idx + 1) % groups.tabs.len()
                        };
                        s.mention_tab = groups.tabs[next_idx].tab;
                        s.popup_active = None;
                        return true;
                    }
                }
            }
            if picks.is_empty() {
                return true;
            }
            if ev.mods.shift {
                let here = at
                    .and_then(|a| picks.iter().position(|p| *p == a))
                    .unwrap_or(0);
                let next = (here + picks.len() - 1) % picks.len();
                s.popup_active = Some((query.start, query.term.clone(), picks[next]));
                true
            } else if picks.len() == 1 {
                let at = picks[0];
                let (query, id) = (query.clone(), rows[at].id.clone());
                choose(s, slot, &query, &id);
                true
            } else {
                let here = at
                    .and_then(|a| picks.iter().position(|p| *p == a))
                    .unwrap_or(0);
                let next = (here + 1) % picks.len();
                s.popup_active = Some((query.start, query.term.clone(), picks[next]));
                true
            }
        }
        rune::Key::Enter if !ev.mods.shift => {
            let Some(at) = at else {
                return false;
            };
            let (query, id) = (query.clone(), rows[at].id.clone());
            choose(s, slot, &query, &id);
            true
        }
        rune::Key::Escape => {
            s.popup_dismissed_at = Some(query.start);
            s.popup_active = None;
            true
        }
        _ => false,
    }
}

fn agent_quota_indicator(s: &UiState, k: &Kit, agent_id: &str) -> Option<El> {
    if let Some(pct) = super::orchestration::agent_min_remaining_pct(s, agent_id, None) {
        let clamped = pct.clamp(0.0, 100.0);
        let rounded = clamped.round() as i32;
        let fill_color = if clamped <= 10.0 {
            k.c.danger.fg
        } else if clamped <= 25.0 {
            k.c.warning.fg
        } else {
            super::agents::color(agent_id, k.dark)
        };
        let bar_w = 56.0_f32;
        let inner_w = if clamped <= 0.0 {
            0.0
        } else {
            (bar_w * (clamped as f32 / 100.0)).clamp(3.0, bar_w)
        };
        let mut track = el()
            .w(bar_w)
            .h(5.0)
            .radius(2.5)
            .fill(k.c.text_base.alpha(if k.dark { 0.14 } else { 0.10 }));
        if inner_w > 0.0 {
            track = track.child(el().w(inner_w).h(5.0).radius(2.5).fill(fill_color));
        }
        return Some(
            row()
                .gap(6.0)
                .center_y()
                .child(track)
                .child(
                    text(format!("{rounded}%"))
                        .font(k.ty.caption())
                        .color(if clamped <= 10.0 {
                            k.c.danger.fg
                        } else if clamped <= 25.0 {
                            k.c.warning.fg
                        } else {
                            k.c.text_muted
                        }),
                )
                .a11y_hidden(),
        );
    }
    let raw = s.account_limits.get(agent_id)?.as_ref()?;
    if raw.get("status").and_then(serde_json::Value::as_str) != Some("available") {
        return None;
    }
    let buckets = raw.get("limits").and_then(serde_json::Value::as_array)?;
    for bucket in buckets {
        if let Some(credits) = bucket.get("credits") {
            if credits
                .get("unlimited")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                return Some(
                    text("∞")
                        .font(k.ty.caption())
                        .color(k.c.text_muted)
                        .a11y_hidden(),
                );
            }
            if let Some(balance) = credits.get("balance").and_then(serde_json::Value::as_str) {
                let formatted = match balance.trim().parse::<f64>() {
                    Ok(v) if v.is_finite() => format!("{v:.2}"),
                    _ => balance.trim().to_string(),
                };
                let unit = credits
                    .get("unit")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let label = match unit {
                    "CNY" => format!("¥{formatted}"),
                    "USD" => format!("${formatted}"),
                    "" => formatted,
                    other => format!("{formatted} {other}"),
                };
                return Some(
                    text(label)
                        .font(k.ty.caption())
                        .color(k.c.text_muted)
                        .a11y_hidden(),
                );
            }
        }
    }
    None
}

fn mount_popup(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    key: &str,
    label: &str,
    slot: Slot,
    state: PopupState,
) {
    if !state.open() {
        return;
    }
    let PopupState::Open { query, rows } = &state else {
        return;
    };
    if rows.is_empty() {
        return;
    }
    let active = active_row(s, &state);
    let look = s.look();
    let anchor = match slot {
        Slot::Session => card_layout_key(s.selected.as_deref(), s.in_split()),
        Slot::Start => "home-card".to_string(),
    };
    let popup_width = rune::memo::layout_with(&anchor, |r| r[2].round())
        .or_else(|| {
            (slot == Slot::Session && !s.in_split())
                .then(|| rune::memo::layout_with("composer-card", |r| r[2].round()))
                .flatten()
        })
        .unwrap_or(560.0)
        .max(320.0);

    let close_query = query.clone();
    layer.push(
        el().key(format!("{key}-scrim"))
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .on_press(move |s: &mut UiState| {
                s.popup_dismissed_at = Some(close_query.start);
                s.popup_active = None;
            }),
    );

    let language = s.cfg.general.language;
    let draft_focus_key = if slot == Slot::Start {
        "start-draft"
    } else {
        "draft"
    };
    let mention_groups = (key == "mention-popup")
        .then(|| mention_popup_groups(s, slot).ok())
        .flatten();

    let header = if let Some(ref groups) = mention_groups {
        let mut tabs_bar = row()
            .key("mention-tabs-bar")
            .w_full()
            .px(6.0)
            .py(4.0)
            .gap(4.0)
            .center_y();
        for g in &groups.tabs {
            let tab_val = g.tab;
            let selected = tab_val == groups.active_tab;
            let mut pill = row()
                .key(format!("mention-tab-{tab_val:?}"))
                .h(26.0)
                .px(10.0)
                .gap(5.0)
                .center_y()
                .radius(k.radius.md)
                .cursor(rune::Cursor::Pointer)
                .role("tab")
                .label(g.label)
                .child(
                    text(g.label.to_string())
                        .font(if selected {
                            k.ty.small_medium
                        } else {
                            k.ty.small
                        })
                        .color(if selected {
                            k.c.text_accent
                        } else {
                            k.c.text_muted
                        }),
                )
                .child(
                    row()
                        .h(15.0)
                        .px(4.5)
                        .center()
                        .radius(k.radius.sm)
                        .fill(if selected {
                            k.c.bg_accent.alpha(if k.dark { 0.22 } else { 0.14 })
                        } else {
                            k.c.text_base.alpha(0.07)
                        })
                        .child(
                            text(g.badge.clone())
                                .font(k.ty.caption())
                                .color(if selected {
                                    k.c.text_accent
                                } else {
                                    k.c.text_faint
                                }),
                        ),
                )
                .on_press(move |s: &mut UiState| {
                    s.mention_tab = tab_val;
                    s.popup_active = None;
                });
            if selected {
                pill = pill.fill(k.c.bg_accent.alpha(if k.dark { 0.18 } else { 0.11 }));
            } else {
                pill = pill.hover(k.c.hover);
            }
            tabs_bar = tabs_bar.child(pill);
        }
        tabs_bar
    } else {
        row()
            .key(format!("{key}-header"))
            .w_full()
            .px(10.0)
            .py(4.0)
            .center_y()
            .child(
                text(label.to_string())
                    .font(k.ty.small_medium)
                    .color(k.c.text_faint),
            )
    };

    let search_bar = mention_groups
        .as_ref()
        .and_then(|groups| match groups.active_tab {
            MentionTab::Sessions => {
                let has_text = !s.mention_session_search.text.is_empty();
                let input = TextInput::new(&s.mention_session_search)
                    .placeholder(tr_ref(language, "Search sessions"))
                    .leading_icon(&rune_kit::glyphs::SEARCH)
                    .leading_icon_size(13.0)
                    .plain()
                    .on_edit(|s: &mut UiState| &mut s.mention_session_search)
                    .on_change(|s: &mut UiState, _: &mut Tx| {
                        s.mention_session_page = 0;
                        s.popup_active = None;
                    })
                    .on_key(move |s: &mut UiState, ev: &rune::KeyEvent, tx: &mut Tx| {
                        let is_commit_or_close =
                            matches!(ev.key, rune::Key::Enter | rune::Key::Escape);
                        let handled = popup_key(s, slot, ev);
                        if handled && is_commit_or_close {
                            tx.focus(draft_focus_key, false);
                        }
                        handled
                    })
                    .build(k)
                    .key("mention-session-search-input")
                    .grow(1.0)
                    .min_w(0.0);
                let mut bar = row()
                    .key("mention-session-search-bar")
                    .w_full()
                    .h(32.0)
                    .px(8.0)
                    .gap(6.0)
                    .center_y()
                    .child(input);
                if has_text {
                    bar = bar.child(
                        rune_kit::IconButton::new(k.glyph.close)
                            .variant(rune_kit::IconButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .label(tr_ref(language, "Clear"))
                            .on_press(|s: &mut UiState| {
                                s.mention_session_search = TextEdit::new("");
                                s.mention_session_page = 0;
                                s.popup_active = None;
                            })
                            .build(k)
                            .key("mention-session-search-clear"),
                    );
                }
                Some(bar)
            }
            MentionTab::Files => {
                let has_text = !s.mention_file_search.text.is_empty();
                let input = TextInput::new(&s.mention_file_search)
                    .placeholder(tr_ref(language, "Search files"))
                    .leading_icon(&rune_kit::glyphs::SEARCH)
                    .leading_icon_size(13.0)
                    .plain()
                    .on_edit(|s: &mut UiState| &mut s.mention_file_search)
                    .on_change(move |s: &mut UiState, _: &mut Tx| {
                        s.mention_file_page = 0;
                        s.popup_active = None;
                        sync_mention_file_search_page(s, slot, false);
                    })
                    .on_key(move |s: &mut UiState, ev: &rune::KeyEvent, tx: &mut Tx| {
                        let is_commit_or_close =
                            matches!(ev.key, rune::Key::Enter | rune::Key::Escape);
                        let handled = popup_key(s, slot, ev);
                        if handled && is_commit_or_close {
                            tx.focus(draft_focus_key, false);
                        }
                        handled
                    })
                    .build(k)
                    .key("mention-file-search-input")
                    .grow(1.0)
                    .min_w(0.0);
                let mut bar = row()
                    .key("mention-file-search-bar")
                    .w_full()
                    .h(32.0)
                    .px(8.0)
                    .gap(6.0)
                    .center_y()
                    .child(input);
                if has_text {
                    bar = bar.child(
                        rune_kit::IconButton::new(k.glyph.close)
                            .variant(rune_kit::IconButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .label(tr_ref(language, "Clear"))
                            .on_press(move |s: &mut UiState| {
                                s.mention_file_search = TextEdit::new("");
                                s.mention_file_page = 0;
                                s.popup_active = None;
                                sync_mention_file_search_page(s, slot, true);
                            })
                            .build(k)
                            .key("mention-file-search-clear"),
                    );
                }
                Some(bar)
            }
            MentionTab::Agents | MentionTab::Bots | MentionTab::Computers => None,
        });

    let pagination_footer = mention_groups.as_ref().and_then(|groups| {
        let active_group = groups.tabs.iter().find(|g| g.tab == groups.active_tab)?;
        let info = active_group.page_info.as_ref()?;
        let active_tab = groups.active_tab;
        let cur_page = info.page;
        let has_prev = info.has_prev;
        let has_next = info.has_next;
        let prev_label = tr_ref(language, "Previous page");
        let prev_arrow = super::art::directional_arrow(
            s,
            k,
            11.5,
            std::f32::consts::PI,
            if has_prev {
                k.c.icon_muted
            } else {
                k.c.icon_faint
            },
        )
        .a11y_hidden();
        let prev_btn = Button::new(prev_label)
            .label_with(move |font, ink| {
                row()
                    .gap(4.0)
                    .center_y()
                    .child(prev_arrow)
                    .child(text(prev_label).font(font).color(ink))
            })
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .disabled(!has_prev)
            .on_press(move |s: &mut UiState| {
                if !has_prev {
                    return;
                }
                match active_tab {
                    MentionTab::Sessions => {
                        s.mention_session_page = cur_page.saturating_sub(1);
                        s.popup_active = None;
                    }
                    MentionTab::Files => {
                        s.mention_file_page = cur_page.saturating_sub(1);
                        s.popup_active = None;
                        sync_mention_file_search_page(s, slot, true);
                    }
                    _ => {}
                }
            })
            .build(k)
            .key("mention-page-prev");
        let next_label = tr_ref(language, "Next page");
        let next_arrow = super::art::directional_arrow(
            s,
            k,
            11.5,
            0.0,
            if has_next {
                k.c.icon_muted
            } else {
                k.c.icon_faint
            },
        )
        .a11y_hidden();
        let next_btn = Button::new(next_label)
            .label_with(move |font, ink| {
                row()
                    .gap(4.0)
                    .center_y()
                    .child(text(next_label).font(font).color(ink))
                    .child(next_arrow)
            })
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .disabled(!has_next)
            .on_press(move |s: &mut UiState| {
                if !has_next {
                    return;
                }
                match active_tab {
                    MentionTab::Sessions => {
                        s.mention_session_page = cur_page + 1;
                        s.popup_active = None;
                    }
                    MentionTab::Files => {
                        s.mention_file_page = cur_page + 1;
                        s.popup_active = None;
                        sync_mention_file_search_page(s, slot, true);
                    }
                    _ => {}
                }
            })
            .build(k)
            .key("mention-page-next");
        Some(
            row()
                .key("mention-pagination-footer")
                .w_full()
                .h(30.0)
                .px(10.0)
                .gap(6.0)
                .center_y()
                .child(
                    text(info.summary.clone())
                        .font(k.ty.caption())
                        .color(k.c.text_faint)
                        .grow(1.0),
                )
                .child(prev_btn)
                .child(next_btn),
        )
    });

    let mut row_els = col()
        .key("popup-rows")
        .w_full()
        .growth(rune::GrowthSpec::default());

    for (i, r) in rows.iter().enumerate() {
        let is_active = active == Some(i);
        let id = r.id.clone();

        if r.id.starts_with("hdr:") {
            let hdr = row()
                .key(format!("{key}-hdr-{i}"))
                .w_full()
                .h(24.0)
                .px(10.0)
                .center_y()
                .child(text(&r.label).font(k.ty.small_medium).color(k.c.text_faint));
            row_els = row_els.child(hdr);
            continue;
        }

        if r.id.starts_with("empty:") {
            let empty_el = row()
                .key(format!("{key}-empty-{i}"))
                .w_full()
                .h(44.0)
                .px(12.0)
                .center()
                .child(text(&r.label).font(k.ty.small).color(k.c.text_faint));
            row_els = row_els.child(empty_el);
            continue;
        }

        let icon_color = if is_active {
            k.c.text_accent
        } else {
            k.c.icon_muted
        };

        let lead_icon = if let Some(agent_id) = id.strip_prefix("a:") {
            el().size(16.0, 16.0)
                .center()
                .child(super::agents::mark(agent_id, 15.0, k.dark))
                .a11y_hidden()
        } else if let Some(bot_id) = id.strip_prefix("b:") {
            let agent = mention_bots(s, slot)
                .into_iter()
                .find(|bot| bot.id == bot_id)
                .map(|bot| bot.spec.agent)
                .unwrap_or_else(|| "agent".into());
            el().size(16.0, 16.0)
                .center()
                .child(super::agents::mark(&agent, 15.0, k.dark))
                .a11y_hidden()
        } else if let Some(rest) = id.strip_prefix("ss:") {
            let (asid, _) = rest.split_once('|').unwrap_or((rest, ""));
            let session_agent = s
                .session_by_id(asid)
                .map(|info| info.agent_id.as_str())
                .unwrap_or("agent");
            el().size(16.0, 16.0)
                .center()
                .child(super::agents::mark(session_agent, 15.0, k.dark))
                .a11y_hidden()
        } else {
            let glyph = if id.starts_with("c:") {
                &super::parts::glyphs::TERMINAL
            } else if id.starts_with("s:") {
                &super::parts::glyphs::WORKFLOW
            } else if id.starts_with("p:") {
                &super::parts::glyphs::COMPUTER
            } else {
                &super::parts::glyphs::DOCUMENT
            };
            rune::icon(glyph, 14.0).color(icon_color).a11y_hidden()
        };

        let mut item = row()
            .key(format!("{key}-opt-{id}"))
            .role("option")
            .label(&r.label)
            .description(&r.description)
            .position_in_set(i + 1, rows.len())
            .focus_selected(is_active)
            .w_full()
            .h(32.0)
            .px(10.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .child(lead_icon);

        let label_font = if is_active {
            rune::TextStyle {
                weight: 500.0,
                ..k.ty.ui_compact
            }
        } else {
            k.ty.ui_compact
        };
        let label_el = text(&r.label)
            .font(label_font)
            .color(if is_active {
                k.c.text_accent
            } else {
                k.c.text_base
            })
            .shrink()
            .truncate()
            .a11y_hidden();

        if let Some(agent_id) = id.strip_prefix("a:") {
            item = item.child(label_el);
            if !r.hint.is_empty() {
                item = item.child(
                    text(&r.hint)
                        .key("hint")
                        .font(k.ty.caption())
                        .color(if is_active {
                            k.c.text_accent.alpha(0.82)
                        } else {
                            k.c.text_faint
                        })
                        .a11y_hidden(),
                );
            }
            item = item.child(el().grow(1.0).min_w(4.0));
            if let Some(quota) = agent_quota_indicator(s, k, agent_id) {
                item = item.child(quota);
            }
        } else if id.starts_with("ss:") {
            item = item.child(label_el.grow(1.0).min_w(0.0));
            if !r.description.is_empty() {
                item = item.child(
                    text(&r.description)
                        .key("desc")
                        .font(k.ty.caption())
                        .color(if is_active {
                            k.c.text_accent.alpha(0.82)
                        } else {
                            k.c.text_faint
                        })
                        .shrink()
                        .truncate()
                        .a11y_hidden(),
                );
            }
        } else if !r.description.is_empty() || !r.hint.is_empty() {
            item = item.child(label_el);
            if !r.hint.is_empty() {
                item = item.child(
                    text(&r.hint)
                        .key("hint")
                        .font(k.ty.ui_compact)
                        .color(if is_active {
                            k.c.text_accent.alpha(0.82)
                        } else {
                            k.c.text_faint
                        })
                        .a11y_hidden(),
                );
            }
            if !r.description.is_empty() {
                item = item.child(
                    text(&r.description)
                        .key("desc")
                        .font(k.ty.ui_compact)
                        .color(if is_active {
                            k.c.text_accent.alpha(0.82)
                        } else {
                            k.c.text_weak
                        })
                        .grow(1.0)
                        .shrink()
                        .truncate()
                        .a11y_hidden(),
                );
            }
        } else {
            item = item.child(label_el.grow(1.0));
        }

        if r.disabled {
            item = item.layer_opacity(0.45).disabled(true);
        } else {
            let q_hover = query.clone();
            let q_press = query.clone();
            let id_clone = id.clone();
            item = item
                .cursor(rune::Cursor::Pointer)
                .on_hover(move |s: &mut UiState| {
                    s.popup_active = Some((q_hover.start, q_hover.term.clone(), i));
                })
                .on_press(move |s: &mut UiState, _tx: &mut Tx| {
                    choose(s, slot, &q_press, &id_clone);
                    _tx.focus(draft_focus_key, false);
                });
        }

        row_els = row_els.child(item);
    }

    let is_mention_panel = mention_groups.is_some();
    let mention_fixed_height = is_mention_panel.then(|| {
        rune::memo::layout_with(&anchor, |r| {
            if r[1] > 200.0 {
                (r[1] - 16.0).clamp(260.0, 436.0)
            } else {
                436.0
            }
        })
        .unwrap_or(436.0)
    });

    let viewport = if is_mention_panel {
        col()
            .key("popup-viewport")
            .role("listbox")
            .label(label)
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .scroll(rune::ScrollSpec {
                stick_bottom: false,
            })
            .clip_soft(0.0)
            .child(row_els)
            .scroll_bar(k)
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
    } else {
        col()
            .key("popup-viewport")
            .role("listbox")
            .label(label)
            .w_full()
            .h((rows.len() as f32 * 34.0 + 6.0).min(320.0))
            .min_h(34.0)
            .scroll(rune::ScrollSpec {
                stick_bottom: false,
            })
            .clip_soft(0.0)
            .child(row_els)
            .scroll_bar(k)
            .w_full()
            .shrink()
            .min_h(0.0)
    };

    let mut panel = col()
        .key(format!("{key}-panel"))
        .preserve_focus_on_press(true)
        .w(popup_width)
        .padding(4.0);
    if let Some(fixed_h) = mention_fixed_height {
        panel = panel.h(fixed_h);
    }
    let mut panel = panel
        .on_press(|_: &mut UiState| {})
        .child(header)
        .child(el().w_full().h(1.0).fill(k.c.border_weak).mb(2.0));
    if let Some(bar) = search_bar {
        panel = panel.child(bar).child(
            el().w_full()
                .h(1.0)
                .fill(k.c.border_weak.alpha(0.7))
                .mb(2.0),
        );
    }
    panel = panel.child(viewport);
    if let Some(footer) = pagination_footer {
        panel = panel
            .child(
                el().w_full()
                    .h(1.0)
                    .fill(k.c.border_weak.alpha(0.7))
                    .mt(2.0),
            )
            .child(footer);
    }

    let panel = look.floating_surface(k, panel, k.radius.lg);

    let anchored_panel = panel
        .anchored_fit(&anchor, rune::Side::Top, rune::Align::Start, 6.0)
        .transition(rune::Transition::opacity().combined(rune::Transition::scale(0.97)))
        .token_motion(k.motion.overlay);

    layer.push(anchored_panel);
}

/// Mount whichever popup the draft calls for, at its field.
pub(super) fn popup(s: &UiState, k: &Kit, layer: &mut Vec<El>, slot: Slot) {
    if let Some((key, label, state)) = current_popup(s, slot) {
        mount_popup(s, k, layer, key, label, slot, state);
    }
}

/// Prompt history picker popup anchored above the composer draft.
pub(super) fn history_popup(s: &UiState, k: &Kit, layer: &mut Vec<El>, slot: Slot) {
    if !s.composer_history_open {
        return;
    }
    let language = s.cfg.general.language;
    let look = s.look();
    let anchor = match slot {
        Slot::Session => card_layout_key(s.selected.as_deref(), s.in_split()),
        Slot::Start => "start-draft".to_string(),
    };

    // Scrim overlay to catch outside clicks
    let close_history = |s: &mut UiState| s.composer_history_open = false;
    layer.push(rune_kit::scrim("prompt-history-scrim", close_history));

    let entries = s.prompt_history_entries_for(slot);
    let count = entries.len();
    let count_text = if count == 1 {
        format!("{count} {}", tr_ref(language, "item"))
    } else {
        format!("{count} {}", tr_ref(language, "items"))
    };

    let header = row()
        .key("prompt-history-header")
        .w_full()
        .px(10.0)
        .py(6.0)
        .center_y()
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(rune::icon(&super::parts::glyphs::TIME, 14.0).color(k.c.text_accent))
                .child(
                    text(tr_ref(language, "Prompt history"))
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base),
                ),
        )
        .child(el().grow(1.0))
        .child(
            text(count_text)
                .font(k.ty.small)
                .color(k.c.text_faint)
                .mr(8.0),
        )
        .child(
            super::icons::header_button(k.glyph.close, tr_ref(language, "Close"))
                .on_press(close_history)
                .build(k)
                .key("prompt-history-close"),
        );

    let mut row_els = col()
        .key("prompt-history-rows")
        .w_full()
        .gap(2.0)
        .px(4.0)
        .py(4.0);

    if entries.is_empty() {
        row_els = row_els.child(
            col().w_full().center().py(18.0).child(
                text(tr_ref(language, "No prompt history yet"))
                    .font(k.ty.ui)
                    .color(k.c.text_faint),
            ),
        );
    } else {
        for (i, entry) in entries.iter().rev().enumerate() {
            let entry_click = entry.clone();
            let prompt = entry.text.as_str();
            let first_line = prompt.lines().next().unwrap_or(prompt);
            let base_text = if first_line.is_empty() && !entry.attachments.is_empty() {
                format!("[{} image(s)]", entry.attachments.len())
            } else if first_line.chars().count() > 70 {
                let s: String = first_line.chars().take(67).collect();
                format!("{s}…")
            } else if prompt.lines().count() > 1 {
                format!("{first_line}…")
            } else {
                first_line.to_string()
            };
            let display_text = if !first_line.is_empty()
                && !entry.attachments.is_empty()
                && !first_line.contains("[Image #")
            {
                format!("{base_text} ({} files)", entry.attachments.len())
            } else {
                base_text
            };

            let item = row()
                .key(format!("prompt-history-item-{i}"))
                .w_full()
                .px(8.0)
                .py(6.0)
                .radius(k.radius.sm)
                .gap(8.0)
                .center_y()
                .cursor(Cursor::Pointer)
                .hover(k.c.hover)
                .on_press(move |s: &mut UiState| {
                    s.apply_prompt_history_entry(slot, &entry_click);
                    match slot {
                        Slot::Session => s.draft.focused = true,
                        Slot::Start => s.start_draft.focused = true,
                    }
                    s.composer_history_open = false;
                    s.commit_prompt_history_recall(slot);
                })
                .child(
                    rune::icon(&super::parts::glyphs::TIME, 12.0)
                        .color(k.c.text_faint)
                        .a11y_hidden(),
                )
                .child(
                    text(display_text)
                        .font(k.ty.ui)
                        .color(k.c.text_base)
                        .shrink()
                        .grow(1.0),
                );
            row_els = row_els.child(item);
        }
    }

    let item_count = entries.len().max(1);
    let viewport = col()
        .key("prompt-history-viewport")
        .role("listbox")
        .label(tr_ref(language, "Prompt history"))
        .w_full()
        .h((item_count as f32 * 34.0).clamp(60.0, 320.0))
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .clip_soft(0.0)
        .child(row_els)
        .scroll_bar(k)
        .shrink()
        .min_h(0.0);

    let footer = row()
        .key("prompt-history-footer")
        .w_full()
        .px(10.0)
        .py(4.0)
        .center_y()
        .child(
            text(tr_ref(language, "Click prompt to recall · Esc to close"))
                .font(k.ty.small)
                .color(k.c.text_faint),
        );

    let panel = col()
        .key("prompt-history-panel")
        .preserve_focus_on_press(true)
        .w(440.0)
        .padding(4.0)
        .modal(true, close_history)
        .on_press(|_: &mut UiState| {})
        .child(header)
        .child(el().w_full().h(1.0).fill(k.c.border_weak).mb(2.0))
        .child(viewport)
        .child(el().w_full().h(1.0).fill(k.c.border_weak).mt(2.0))
        .child(footer);

    let panel = look.floating_surface(k, panel, k.radius.lg);

    let anchored_panel = panel
        .anchored_fit(&anchor, rune::Side::Top, rune::Align::Start, 6.0)
        .transition(rune::Transition::opacity().combined(rune::Transition::scale(0.97)))
        .token_motion(k.motion.overlay);

    layer.push(anchored_panel);
}

// ---- pills --------------------------------------------------------------------------

/// Remember what the pills show for the open session's agent and folder, so a
/// new session there starts with it.
fn remember(s: &mut UiState) {
    let Some(info) = s.current().cloned() else {
        return;
    };
    let Some(cwd) = info.directory else { return };
    s.edit(ConfigEdit::Remember {
        agent: info.agent_id,
        cwd,
        model: info
            .model
            .map(|m| format!("{}/{}", m.provider_id, m.model_id)),
        mode: info.mode,
    });
}

pub(super) fn switch_model(s: &mut UiState, provider_id: String, model_id: String) {
    s.menu = None;
    let Some(asid) = s.selected.clone() else {
        return;
    };
    let current = s
        .current()
        .and_then(|i| i.model.as_ref())
        .or_else(|| s.catalog.as_ref()?.catalog.defaults.model.as_ref());
    let model = choose_model(s.catalog.as_deref(), current, provider_id, model_id);
    apply_session_model(s, asid, model);
}

pub(super) fn choose_model(
    view: Option<&crate::hub::CatalogView>,
    current: Option<&ModelRef>,
    provider_id: String,
    model_id: String,
) -> ModelRef {
    let mut model = ModelRef {
        provider_id,
        model_id,
        variant: None,
    };
    model.variant = current
        .and_then(|m| m.variant.as_ref())
        .filter(|level| {
            view.and_then(|v| super::labels::catalog_model_info(v, &model))
                .and_then(|entry| entry.variants.as_ref())
                .is_some_and(|variants| variants.iter().any(|v| v.id == level.as_str()))
        })
        .cloned();
    model
}

fn apply_session_model(s: &mut UiState, asid: String, model: ModelRef) {
    let comp = s
        .computer_of_session(&asid)
        .unwrap_or_else(|| s.current_computer().to_string());
    if let Some(info) = s.session_mut_by_id(&asid) {
        info.model = Some(model.clone());
    }
    let key = (comp.clone(), asid.clone());
    s.deferred_model_switches.remove(&key);
    s.staged_session_models.insert(key, model.clone());
    s.sync_session_computer(&comp, &asid);
    s.send(Command::Compose(ComposeCommand::SwitchModel {
        asid: AgentSessionId(asid),
        model,
    }));
    remember(s);
}

pub(super) fn switch_effort(s: &mut UiState, slot: Slot, variant: Option<String>) {
    s.menu = None;
    let view = match slot {
        Slot::Start => s.start_catalog.as_deref(),
        Slot::Session => s.catalog.as_deref(),
    };
    let Some(view) = view else { return };
    let base_model = match slot {
        Slot::Start => super::home::effective_start_model(s),
        Slot::Session => s
            .current()
            .and_then(|i| i.model.clone())
            .or_else(|| view.catalog.defaults.model.clone())
            .or_else(|| {
                view.catalog
                    .models
                    .iter()
                    .find(|m| m.enabled)
                    .map(|m| ModelRef {
                        provider_id: m.provider_id.clone(),
                        model_id: m.id.clone(),
                        variant: None,
                    })
            }),
    };
    let Some(mut model) = base_model else {
        return;
    };
    let offered = super::labels::catalog_model_info(view, &model).and_then(|m| m.variants.as_ref());
    if !offered.is_some_and(|levels| {
        !levels.is_empty()
            && variant
                .as_ref()
                .is_none_or(|level| levels.iter().any(|v| &v.id == level))
    }) {
        return;
    }
    model.variant = variant;
    match slot {
        Slot::Start => {
            s.start_model = Some(model);
            s.start_model_explicit = true;
        }
        Slot::Session => {
            if let Some(asid) = s.selected.clone() {
                apply_session_model(s, asid, model);
            }
        }
    }
}

pub(super) fn switch_mode(s: &mut UiState, mode: String) {
    s.menu = None;
    let Some(asid) = s.selected.clone() else {
        return;
    };
    let comp = s
        .computer_of_session(&asid)
        .unwrap_or_else(|| s.current_computer().to_string());
    if let Some(info) = s.session_mut_by_id(&asid) {
        info.mode = Some(mode.clone());
    }
    s.sync_session_computer(&comp, &asid);
    s.send(Command::Compose(ComposeCommand::SwitchMode {
        asid: AgentSessionId(asid),
        mode,
    }));
    remember(s);
}

/// A pill-sized button that opens `menu` (toggling it).
pub fn pill(s: &UiState, k: &Kit, key: &str, label: String, open: bool, menu: OpenMenu) -> El {
    let [c0, c1, _] = crate::theme::look::highlight_colors_for(k, k.dark);
    let e = Button::new(label)
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .expanded(open)
        .on_press(move |s: &mut UiState| s.toggle_composer_menu(menu.clone()))
        .build(k)
        .key(key.to_string())
        .radius(k.radius.lg)
        .h(32.0)
        .px(12.0)
        .py(0.0)
        .border(0.0, c0.alpha(0.0));
    if open {
        e.linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [(0.0, c0.alpha(0.20)), (1.0, c1.alpha(0.14))],
        )
    } else {
        e.fill(k.c.layer_01.alpha(s.look().surface_alpha(0.55)))
    }
}

/// The model menu: App-style searchable, provider-grouped picker with inline effort chips.
/// `on_pick(state, provider, model)` runs on a choice.
#[allow(clippy::too_many_arguments)]
pub fn model_menu(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    kind: OpenMenu,
    scope: &str,
    slot: Slot,
    agent_id: &str,
    open: bool,
    label: String,
    catalog: Option<&crate::hub::CatalogView>,
    models: &[(String, String, String)],
    current: Option<&ModelRef>,
    on_pick: impl Fn(&mut UiState, String, String) + Clone + 'static,
) -> El {
    let key = match kind {
        OpenMenu::StartModel => "start-model",
        _ => "model",
    };
    let key = format!("{key}-{scope}");
    let trigger = pill(s, k, &format!("{key}-pill"), label, open, kind);
    super::model_picker::popup(
        s, k, layer, &key, trigger, open, slot, agent_id, catalog, models, current, on_pick,
    )
}

/// The branch menu: the folder's local branches, the checked-out one ticked.
pub fn branch_menu(
    k: &Kit,
    layer: &mut Vec<El>,
    kind: OpenMenu,
    open: bool,
    cwd: &str,
    info: &crate::model::compose::BranchInfo,
) -> Option<El> {
    let current = info.current.clone()?;
    let key = match kind {
        OpenMenu::StartBranch => "start-branch",
        _ => "branch",
    };
    let clipped = super::timeline::clip(&current, 32);
    if info.local.len() < 2 {
        return Some(
            row()
                .key(key)
                .gap(6.0)
                .center_y()
                .help(current)
                .child(rune::icon(&super::icons::BRANCH, 14.0).color(k.c.icon_muted))
                .child(text(clipped).font(k.ty.small).color(k.c.text_muted))
                .h(28.0)
                .px(10.0)
                .radius(k.radius.lg),
        );
    }
    let trigger = Button::new(current.clone())
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .expanded(open)
        .label_with(move |font, ink| {
            row()
                .gap(6.0)
                .center_y()
                .child(rune::icon(&super::icons::BRANCH, 14.0).color(ink))
                .child(text(clipped).font(font).color(ink))
        })
        .help(current)
        .on_press(move |s: &mut UiState| s.toggle_composer_menu(kind.clone()))
        .build(k)
        .key(format!("{key}-pill"))
        .h(28.0)
        .px(10.0)
        .py(0.0)
        .radius(k.radius.lg);
    let menu = Menu::new(key)
        .placement(rune_kit::Placement::TopStart)
        .trigger(trigger)
        .open(open)
        .on_close(|s: &mut UiState| s.menu = None);
    Some(branch_items(menu, cwd, info).build(k, layer))
}

/// The folder's local branches as menu items, the checked-out one ticked.
pub(super) fn branch_items(
    mut menu: Menu,
    cwd: &str,
    info: &crate::model::compose::BranchInfo,
) -> Menu {
    for branch in &info.local {
        let (cwd, name) = (cwd.to_string(), branch.clone());
        menu = menu.item(
            MenuItem::new(branch.clone())
                .checked(info.current.as_ref() == Some(branch))
                .on_select(move |s: &mut UiState| {
                    s.menu = None;
                    s.send(Command::Compose(ComposeCommand::Checkout {
                        cwd: cwd.clone(),
                        branch: name.clone(),
                    }));
                }),
        );
    }
    menu
}

/// Catalogue models as `(provider, id, name)`, enabled ones only.
pub fn catalog_models(view: &crate::hub::CatalogView) -> Vec<(String, String, String)> {
    view.catalog
        .models
        .iter()
        .filter(|m| m.enabled)
        .map(|m| {
            let name = if m.name.trim().is_empty() || m.name == m.id {
                super::labels::format_model_name(
                    &ModelRef {
                        provider_id: m.provider_id.clone(),
                        model_id: m.id.clone(),
                        variant: None,
                    },
                    &m.id,
                    None,
                )
            } else {
                m.name.clone()
            };
            (m.provider_id.clone(), m.id.clone(), name)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn effort_menu(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    scope: &str,
    slot: Slot,
    open: bool,
    current: Option<&str>,
    variants: &[String],
) -> El {
    let label = current
        .map(super::labels::readable_catalog_id)
        .unwrap_or_else(|| "Default".into());
    let mut menu = Menu::new(format!("effort-{scope}"))
        .placement(rune_kit::Placement::TopStart)
        .trigger(pill(
            s,
            k,
            "effort-pill",
            label,
            open,
            match slot {
                Slot::Start => OpenMenu::StartEffort,
                Slot::Session => OpenMenu::Effort,
            },
        ))
        .open(open)
        .min_width(160.0)
        .on_close(|s: &mut UiState| s.menu = None);
    menu = menu.item(
        MenuItem::new("Default")
            .checked(current.is_none())
            .on_select(move |s: &mut UiState| switch_effort(s, slot, None)),
    );
    for variant in variants {
        let name = variant.clone();
        menu = menu.item(
            MenuItem::new(super::labels::readable_catalog_id(variant))
                .checked(current == Some(variant.as_str()))
                .on_select(move |s: &mut UiState| switch_effort(s, slot, Some(name.clone()))),
        );
    }
    menu.build(k, layer)
}

pub const AGENT_ICON: f32 = 16.0;
pub const SEND_ICON: f32 = 18.0;
pub const COMPACT_ACTION_SIZE: f32 = 28.0;
pub const COMPACT_SEND_ICON: f32 = 15.0;
pub const COMPACT_FOOTER_H: f32 = 26.0;
pub const COMPACT_MAX_ROWS: usize = 6;

/// Whether session composers use the compact inline-growing multi-tile chrome.
/// Depends strictly on visible tile topology (never on focus/hover) so moving
/// across split panes produces zero height shift.
pub fn is_compact_tile(s: &UiState) -> bool {
    s.has_multiple_visible_tiles()
}

pub fn body() -> El {
    col().w_full().gap(12.0).px(24.0).pt(16.0).pb(14.0)
}

pub fn attachment_button(
    s: &UiState,
    k: &Kit,
    language: crate::config::Language,
    start: Option<PathBuf>,
    enabled: bool,
    key: &str,
) -> El {
    attachment_button_sized(s, k, language, start, enabled, key, false)
}

pub fn attachment_button_sized(
    s: &UiState,
    k: &Kit,
    language: crate::config::Language,
    start: Option<PathBuf>,
    enabled: bool,
    key: &str,
    compact: bool,
) -> El {
    let attach_help = format!(
        "{} · {}",
        tr_ref(language, "Add files or an image"),
        crate::platform::keys::label("Primary+V")
    );
    let attach_press = move |_: &mut UiState| {
        crate::platform::dialogs::attach_files(start.clone());
    };
    let ctrl_size = if compact {
        ControlSize::Large
    } else {
        ControlSize::ExtraLarge
    };
    super::art::icon_button(
        s,
        k,
        "chrome.attach",
        &super::parts::glyphs::ATTACH,
        ctrl_size,
        k.c.icon_muted,
    )
    .variant(rune_kit::IconButtonVariant::GhostMuted)
    .label(tr_ref(language, "Attach"))
    .help(attach_help)
    .disabled(!enabled)
    .on_press(attach_press)
    .build(k)
    .key(key)
}

/// One editor, key handling and attachment paste path for both composer contexts.
fn newline_key(s: &mut UiState, slot: Slot, ev: &rune::KeyEvent) -> bool {
    if ev.key != rune::Key::Enter || ev.mods.ctrl || ev.mods.cmd || ev.mods.alt || ev.mods.shift {
        return false;
    }
    let draft = draft_of_mut(s, slot);
    if draft.key(ev, None).submit {
        draft.insert("\n");
    }
    on_draft_change(s, slot);
    true
}

pub(super) fn draft_pill_style(k: &Kit) -> impl Fn(&str) -> PillStyle {
    let accent = k.c.bg_accent;
    let info = k.c.info.icon;
    let success = k.c.success.icon;
    move |id| {
        if id.starts_with("agent:") {
            PillStyle::default().bg(accent.alpha(0.24)).fg(accent)
        } else if id.starts_with("session:") {
            PillStyle::default().bg(success.alpha(0.20)).fg(success)
        } else if id.starts_with("computer:") {
            PillStyle::default().bg(accent.alpha(0.22)).fg(accent)
        } else if id.starts_with("file:") {
            PillStyle::default().bg(info.alpha(0.18)).fg(info)
        } else if id.starts_with("image:") {
            PillStyle::default()
                .bg(info.mix(accent, 0.4).alpha(0.22))
                .fg(accent)
                .icon(&PHOTO)
        } else {
            PillStyle::default()
        }
    }
}

pub(super) struct DraftInlineVisual {
    pub(super) pixels: rune::Pixels,
    pub(super) width: f32,
    pub(super) ascent: f32,
    pub(super) descent: f32,
    pub(super) label: String,
}

fn draft_inline_images_for(
    s: &UiState,
    draft: &TextEdit,
    staged: &[crate::model::compose::StagedFile],
    comp: &str,
    compact: bool,
) -> (
    std::collections::HashMap<String, DraftInlineVisual>,
    std::collections::HashMap<String, PathBuf>,
) {
    let mut visuals = std::collections::HashMap::new();
    let mut paths = std::collections::HashMap::new();
    let target_h = if compact { 32.0_f32 } else { 48.0_f32 };
    let min_h = if compact { 18.0_f32 } else { 24.0_f32 };
    let max_w = if compact { 96.0_f32 } else { 132.0_f32 };
    for (range, id) in draft.pills() {
        let Some(token) = id
            .strip_prefix("image:")
            .and_then(|t| t.parse::<u64>().ok())
        else {
            continue;
        };
        let resolved = staged
            .iter()
            .find(|f| f.draft_token == Some(token))
            .and_then(|f| resolve_staged_preview(comp, &f.path))
            .or_else(|| s.pending_image_previews.get(&token).cloned());
        let Some(path) = resolved.filter(|p| p.is_file()) else {
            continue;
        };
        paths.insert(id.to_owned(), path.clone());
        let Some(images) = s.images.as_ref() else {
            continue;
        };
        let image = super::parts::images::picture_file(images, &path);
        // Keep the pixels alive even on the first frame, before asynchronous
        // decoding finishes. The image cache holds weak references: dropping
        // this handle would leave only the label and restart loading next frame.
        let [w, h] = image
            .size()
            .or_else(|| super::parts::images::dimensions(&path))
            .unwrap_or([4, 3]);
        if w == 0 || h == 0 {
            continue;
        }
        let aspect = w as f32 / h as f32;
        let draw_w = (target_h * aspect).clamp(24.0, max_w).round();
        let draw_h = (draw_w / aspect).clamp(min_h, target_h).round();
        let ascent = (draw_h - 6.0).max(14.0);
        let descent = (draw_h - ascent).max(4.0);
        let label = draft.text.get(range).unwrap_or("Image").to_owned();
        visuals.insert(
            id.to_owned(),
            DraftInlineVisual {
                pixels: image.pixels().clone(),
                width: draw_w,
                ascent,
                descent,
                label,
            },
        );
    }
    (visuals, paths)
}

#[cfg(test)]
fn draft_inline_images(
    s: &UiState,
    slot: Slot,
) -> (
    std::collections::HashMap<String, DraftInlineVisual>,
    std::collections::HashMap<String, PathBuf>,
) {
    draft_inline_images_sized(s, slot, false)
}

fn draft_inline_images_sized(
    s: &UiState,
    slot: Slot,
    compact: bool,
) -> (
    std::collections::HashMap<String, DraftInlineVisual>,
    std::collections::HashMap<String, PathBuf>,
) {
    let draft = draft_of(s, slot);
    let comp = match slot {
        Slot::Start => s.current_computer().to_owned(),
        Slot::Session => s.active_session_computer(),
    };
    draft_inline_images_for(s, draft, staged_of(s, slot), &comp, compact)
}

pub(super) fn parked_inline_images(
    s: &UiState,
    tile_idx: usize,
    compact: bool,
) -> std::collections::HashMap<String, DraftInlineVisual> {
    let Some(tile) = s.tiles.get(tile_idx) else {
        return std::collections::HashMap::new();
    };
    let comp = s.tile_computer(tile_idx);
    draft_inline_images_for(s, &tile.slot.draft, &tile.slot.staged, &comp, compact).0
}

pub fn editor(
    s: &UiState,
    k: &Kit,
    slot: Slot,
    placeholder: &str,
    min_rows: usize,
    max_rows: usize,
) -> El {
    editor_sized(s, k, slot, placeholder, min_rows, max_rows, false)
}

pub fn editor_sized(
    s: &UiState,
    k: &Kit,
    slot: Slot,
    placeholder: &str,
    min_rows: usize,
    max_rows: usize,
    compact: bool,
) -> El {
    let language = s.cfg.general.language;
    let (inline_visuals, pill_paths) = draft_inline_images_sized(s, slot, compact);
    TextArea::new(draft_of(s, slot))
        .placeholder(placeholder)
        .label(tr_ref(
            language,
            if slot == Slot::Start {
                "First prompt"
            } else {
                "Draft"
            },
        ))
        .width(None)
        .auto_grow(min_rows, max_rows)
        .pill_style(draft_pill_style(k))
        .pill_inline_image(move |id| {
            let v = inline_visuals.get(id)?;
            Some(
                rune::InlineImage::new(v.pixels.clone(), v.width, v.ascent, v.descent)
                    .label(v.label.clone()),
            )
        })
        .on_pill_press(move |s: &mut UiState, id, _, _| {
            if let Some(path) = pill_paths.get(id) {
                s.open_attachment_image(path);
                return true;
            }
            false
        })
        .on_edit(move |s: &mut UiState| draft_of_mut(s, slot))
        .on_change(move |s: &mut UiState, _: &mut Tx| on_draft_change(s, slot))
        .on_key(move |s: &mut UiState, ev: &rune::KeyEvent, tx: &mut Tx| {
            if super::keymap::intercept_global_key(s, ev, tx) {
                return true;
            }
            if draft_of(s, slot).preedit().is_some() {
                return false;
            }
            if popup_key(s, slot, ev) {
                return true;
            }
            if slot == Slot::Session
                && ev.key == rune::Key::Tab
                && !ev.mods.ctrl
                && !ev.mods.alt
                && !ev.mods.cmd
                && !ev.mods.shift
                && accept_prompt_suggestion(s)
            {
                return true;
            }
            if super::keymap::bind_matches_cfg(
                super::keymap::entry(super::keymap::Action::Send),
                &s.cfg.keymap,
                ev,
                tx,
            ) {
                match slot {
                    Slot::Start => super::home::submit_start(s),
                    Slot::Session => submit_session(s),
                }
                return true;
            }
            if slot == Slot::Start {
                if ev.key == rune::Key::Up
                    && !ev.mods.cmd
                    && !ev.mods.alt
                    && ((s.start_draft.text.is_empty() && s.start_staged.is_empty())
                        || s.active_prompt_history_cursor(Slot::Start).is_some())
                    && s.prompt_history_prev_for(Slot::Start)
                {
                    return true;
                }
                if ev.key == rune::Key::Down
                    && !ev.mods.cmd
                    && !ev.mods.alt
                    && s.active_prompt_history_cursor(Slot::Start).is_some()
                    && s.prompt_history_next_for(Slot::Start)
                {
                    return true;
                }
                if ev.key == rune::Key::Escape
                    && !(ev.mods.ctrl
                        || ev.mods.alt
                        || ev.mods.shift
                        || ev.mods.cmd
                        || ev.mods.logo)
                {
                    if s.composer_history_open {
                        s.composer_history_open = false;
                        return true;
                    }
                    if s.active_prompt_history_cursor(Slot::Start).is_some() {
                        s.reset_prompt_history_cursor_for(Slot::Start);
                        return true;
                    }
                    let leaving_page =
                        super::keymap::esc_step(s) == Some(super::keymap::EscStep::Page);
                    if super::keymap::escape(s) {
                        if leaving_page {
                            s.start_draft.focused = false;
                        }
                        return true;
                    }
                }
                return newline_key(s, slot, ev) || super::keymap::field_key(s, ev, tx, false);
            }
            if newline_key(s, slot, ev) {
                return true;
            }
            if ev.key == rune::Key::Escape && s.composer_history_open {
                s.composer_history_open = false;
                return true;
            }
            if ev.key == rune::Key::Up
                && !ev.mods.cmd
                && !ev.mods.alt
                && ((s.draft.text.is_empty() && s.staged.is_empty())
                    || s.active_prompt_history_cursor(Slot::Session).is_some())
                && s.prompt_history_prev_for(Slot::Session)
            {
                return true;
            }
            if ev.key == rune::Key::Down
                && !ev.mods.cmd
                && !ev.mods.alt
                && s.active_prompt_history_cursor(Slot::Session).is_some()
                && s.prompt_history_next_for(Slot::Session)
            {
                return true;
            }
            if ev.key == rune::Key::Escape
                && s.active_prompt_history_cursor(Slot::Session).is_some()
            {
                s.reset_prompt_history_cursor_for(Slot::Session);
                return true;
            }
            if ev.key == rune::Key::Escape && s.error.is_some() {
                s.error = None;
                return true;
            }
            if ev.key == rune::Key::Escape && s.show_diff {
                s.show_diff = false;
                return true;
            }
            // Alt+Enter while the agent works: queue after this turn.
            if super::keymap::bind_matches_cfg(
                super::keymap::entry(super::keymap::Action::Queue),
                &s.cfg.keymap,
                ev,
                tx,
            ) && s.busy()
            {
                queue_session(s);
                return true;
            }
            // Sidebar, pane, and composer keys, ahead of the field's caret moves.
            let at_end = caret_at_end(&s.draft);
            super::keymap::field_key(s, ev, tx, at_end)
        })
        .on_input_paste(|s: &mut UiState, content, _: &mut Tx| take_paste(s, content))
        .build(&bare_field_sized(k, compact))
        .motion(s.look().focus_fade())
        .key(if slot == Slot::Start {
            "start-draft"
        } else {
            "draft"
        })
        .w_full()
}

/// Unique layout key for a composer card so split tiles each measure their own width.
pub(super) fn card_layout_key(asid: Option<&str>, in_split: bool) -> String {
    if in_split {
        if let Some(id) = asid.filter(|id| !id.is_empty()) {
            return format!("composer-card-{id}");
        }
    }
    "composer-card".to_string()
}

/// The same controls and metrics for focused and parked session composers.
pub(super) fn session_footer(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    asid: Option<&str>,
    catalog: Option<&crate::hub::CatalogView>,
    _diff_stat: &crate::model::types::DiffStat,
    parked: Option<usize>,
) -> El {
    use super::composer_row as controls_row;
    let compact_tile = is_compact_tile(s);
    let footer_h = if compact_tile { COMPACT_FOOTER_H } else { 32.0 };
    let footer_gap = if compact_tile { 6.0 } else { 8.0 };
    let pill_radius = if compact_tile {
        k.radius.md
    } else {
        k.radius.lg
    };
    let language = s.cfg.general.language;
    let busy = asid.is_some_and(|id| s.session_busy(id));
    let show_stop = asid.is_some() && busy && (parked.is_some() || s.voice.is_none());
    let mut right_w = 0.0_f32;
    if asid.is_some() {
        let ctx_w = rune::text::measure(tr_ref(language, "Context"), &[], k.ty.small_medium, None)
            .0
            .max(if compact_tile { 70.0 } else { 84.0 });
        right_w += ctx_w + if compact_tile { 18.0 } else { 26.0 } + footer_gap;
    }
    if show_stop {
        let stop_w = rune::text::measure(tr_ref(language, "Stop"), &[], k.ty.small_medium, None).0;
        right_w += if compact_tile {
            (stop_w + 34.0).max(84.0)
        } else {
            (stop_w + 48.0).max(108.0)
        };
    }
    let card_key = card_layout_key(asid, s.in_split());
    let card_w = rune::memo::layout_with(&card_key, |r| r[2].round()).or_else(|| {
        (!s.in_split())
            .then(|| rune::memo::layout_with("composer-card", |r| r[2].round()))
            .flatten()
    });
    let room = card_w.map_or(f32::INFINITY, |w| (w - right_w).max(0.0));
    let own_line = asid
        .and_then(|id| controls_row::Controls::for_session(s, id, catalog))
        .map(|c| {
            controls_row::own_line_sized(s, &c, catalog, k, layer, room, compact_tile)
                .key("composer-controls")
        });
    let mut footer = row()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .min_h(footer_h)
        .gap(footer_gap)
        .center_y();
    if let Some(controls) = own_line {
        footer = footer.child(controls.w(0.0).grow(1.0).shrink().min_w(0.0).clip_soft(0.0));
    } else if busy {
        footer = footer.child(el().grow(1.0));
    }
    if let Some(asid) = asid {
        let trigger = super::timeline::context_meter_sized(s, k, asid, compact_tile)
            .unwrap_or_else(|| {
                let target = asid.to_string();
                Button::new(tr_ref(language, "Context"))
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| super::parts::context::open(s, &target))
                    .build(k)
                    .h(footer_h)
                    .px(if compact_tile { 9.0 } else { 12.0 })
                    .py(0.0)
                    .radius(pill_radius)
                    .fill(k.c.layer_01.alpha(s.look().surface_alpha(0.55)))
                    .border(0.0, k.c.bg_accent.alpha(0.0))
            });
        footer = footer.child(super::parts::context::popover(s, k, layer, asid, trigger));
    }
    if let Some(i) = parked {
        footer = el()
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .on_background_press(move |s: &mut UiState| s.focus_tile(i))
            .child(footer.inert().w_full());
    }
    let mut bar = row()
        .key("composer-footer")
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(footer_gap)
        .child(footer);
    if let Some(asid) = asid.filter(|_| show_stop) {
        let target = AgentSessionId(asid.to_owned());
        bar = bar.child(
            Button::new(tr_ref(language, "Stop"))
                .variant(ButtonVariant::Danger)
                .control_size(if compact_tile {
                    ControlSize::Small
                } else {
                    ControlSize::Regular
                })
                .shortcut(super::keymap::label_with(
                    super::keymap::Action::Stop,
                    Some(&s.cfg.keymap),
                ))
                .on_press(move |s: &mut UiState| {
                    if let Some(i) = parked {
                        s.focus_tile(i);
                    }
                    s.send(Command::Interrupt(target.clone()));
                })
                .build(k)
                .key("stop")
                .h(footer_h)
                .radius(pill_radius),
        );
    }
    bar
}

pub fn view(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let look = s.look();
    let language = s.cfg.general.language;
    let busy = s.busy();
    let has_session = s.selected.is_some();
    let focused = s.draft.focused && has_session;
    let start = s
        .current()
        .and_then(|i| i.directory.clone().map(PathBuf::from));
    let has_text = ready_to_send(s, Slot::Session) || has_pending_staging(s, Slot::Session);
    let in_split = s.in_split();
    let compact_tile = is_compact_tile(s);
    let action_sz = if compact_tile {
        COMPACT_ACTION_SIZE
    } else {
        36.0
    };
    let send_icon_sz = if compact_tile {
        COMPACT_SEND_ICON
    } else {
        SEND_ICON
    };
    let send_radius = if compact_tile {
        k.radius.md
    } else {
        k.radius.lg
    };

    // The row under (or inline beside) the field: the session's tools on the
    // left, dictation / send actions on the right.
    let attach =
        attachment_button_sized(s, k, language, start, has_session, "attach", compact_tile);
    // Measure the actual card so controls also fold inside split panes.
    use super::composer_row::{ACTION_GAP, CARD_PAD, COMPACT_ACTION_GAP};
    let action_gap = if compact_tile {
        COMPACT_ACTION_GAP
    } else {
        ACTION_GAP
    };
    let card_key = card_layout_key(s.selected.as_deref(), in_split);
    let inner = rune::memo::layout_with(&card_key, |r| r[2].round())
        .map_or(f32::INFINITY, |w| w - CARD_PAD - 24.0);
    let tools = row()
        .gap(action_gap)
        .center_y()
        .flex_wrap()
        .shrink()
        .min_w(0.0)
        .child(attach)
        .children(s.plugins.render_composer_tools(s, k, layer, Slot::Session));
    let mut actions = row().key("composer-actions").gap(action_gap).center_y();
    if s.cfg.voice.usable() || s.voice.is_some() {
        actions = actions.child(
            super::voice::controls_sized(s, k, inner - 110.0, compact_tile)
                .unwrap_or_else(|| super::voice::mic_button_sized(s, k, compact_tile)),
        );
    }
    let suggestion = active_prompt_suggestion(s).map(str::to_owned);
    let primary_action = if suggestion.is_some() {
        Button::new(tr_ref(language, "Accept suggestion"))
            .label_with(move |_, ink| rune::icon(&ACCEPT_SUGGESTION, send_icon_sz).color(ink))
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Regular)
            .shortcut("Tab")
            .help(tr_ref(language, "Accept suggestion"))
            .on_press(|s: &mut UiState| {
                accept_prompt_suggestion(s);
            })
            .build(k)
            .key("accept-suggestion")
            .size(action_sz, action_sz)
            .radius(send_radius)
    } else {
        let send_icon =
            super::art::icon_or_glyph(s, "chrome.send", &SEND, send_icon_sz, k.c.submit_fg);
        let send = Button::new(tr_ref(language, "Send"))
            .label_with(move |_, _| send_icon)
            .variant(ButtonVariant::Submit)
            .control_size(ControlSize::Regular)
            .disabled(!has_session || !has_text || s.pending_submit.is_some())
            .shortcut(super::keymap::label_with(
                super::keymap::Action::Send,
                Some(&s.cfg.keymap),
            ))
            .help(tr_ref(language, "Send"))
            .on_press(submit_session)
            .build(k)
            .key("send")
            .size(action_sz, action_sz)
            .radius(send_radius);
        el().key("session-send-burst-anchor")
            .size(action_sz, action_sz)
            .children(s.fx_on().then(|| {
                super::fx::send_burst_slot("session-send-burst", send_radius, k.c.bg_accent).inert()
            }))
            .child(look.glow(
                send,
                k.c.bg_accent,
                if has_text && has_session { 0.9 } else { 0.0 },
            ))
    };
    if s.voice.is_none() {
        actions = actions.child(primary_action);
    }

    popup(s, k, layer, Slot::Session);
    history_popup(s, k, layer, Slot::Session);
    let mut card = if compact_tile {
        col().w_full().gap(4.0).px(8.0).py(6.0)
    } else if in_split {
        col().w_full().gap(4.0).px(16.0).pt(8.0).pb(8.0)
    } else {
        body()
    }
    .key(card_key);

    if s.drop_hover {
        card = card.child(drop_hint(k, &look, language));
    }
    let placeholder = if let Some(suggestion) = suggestion.as_deref() {
        suggestion
    } else if has_session {
        tr_ref(language, "Message…")
    } else {
        tr_ref(language, "Pick a session first")
    };
    let draft_editor = editor_sized(
        s,
        k,
        Slot::Session,
        placeholder,
        if in_split { 1 } else { 2 },
        if compact_tile { COMPACT_MAX_ROWS } else { 12 },
        compact_tile,
    );
    let draft_editor =
        if let Some(voice) = s.voice.as_ref().filter(|v| !v.partial.trim().is_empty()) {
            let mut preview = s.draft.text.clone();
            if !preview.is_empty() && !preview.ends_with(char::is_whitespace) {
                preview.push(' ');
            }
            preview.push_str(&voice.partial);
            // The real draft determines height and stays untouched until final transcription.
            el().key("voice-draft-preview")
                .w_full()
                .child(draft_editor.opacity(0.0))
                .child(
                    col()
                        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                        .clip_soft(0.0)
                        .scroll(rune::ScrollSpec { stick_bottom: true })
                        .on_press(|_: &mut UiState| {})
                        .child(text(preview).font(k.ty.body).color(k.c.text_base)),
                )
        } else {
            draft_editor
        };

    if compact_tile && s.voice.is_none() {
        let inline_row = row()
            .key("composer-inline-row")
            .w_full()
            .gap(6.0)
            .child(tools.h(action_sz).self_end())
            .child(draft_editor.w(0.0).grow(1.0).shrink().min_w(0.0))
            .child(actions.h(action_sz).self_end());
        card = card.child(inline_row);
    } else {
        let action_bar = row()
            .w_full()
            .min_h(action_sz)
            .center_y()
            .child(tools)
            .child(el().grow(1.0))
            .child(actions);
        card = card.child(draft_editor).child(action_bar.w_full());
    }

    // Keep focus visible without competing with the message content.
    let card = composer_card_sized(k, &look, card, focused, busy, s.drop_hover, compact_tile)
        .on_hover_change(|s: &mut UiState, inside, tx| {
            if inside
                && s.menu.is_none()
                && s.row_menu.is_none()
                && s.context_open.is_none()
                && s.zoom.is_none()
                && !s.timeline_search.active
                && s.tile_drag.is_none()
                && s.tile_card_drag.is_none()
                && s.draft.preedit().is_none()
            {
                let changed = !s.draft.focused || s.term.sink.focused;
                s.draft.focused = true;
                s.term.sink.focused = false;
                tx.focus("draft", false);
                if !changed && tx.focused() == Some("draft") {
                    tx.live_only();
                }
            } else {
                tx.live_only();
            }
        })
        .on_drop_files(|s: &mut UiState, files, _| attach_dropped_files(s, files))
        .on_drop_hover(|s: &mut UiState, over, _| s.drop_hover = over);

    // Single tile: centered reading column (`FEED_MAX_W`). Multiple tiles:
    // 100% tile width with comfortable horizontal padding matching the feed.
    let full_width = s.has_multiple_visible_tiles();
    let mut deck = col()
        .key("composer-deck")
        .w_full()
        .gap(if compact_tile { 4.0 } else { 6.0 });
    if !full_width {
        deck = deck.max_w(super::timeline::FEED_MAX_W);
    }
    if let Some(asid) = s.selected.as_deref() {
        if let Some(cards) = session_pending_cards(s, k, &look, asid) {
            deck = deck.child(cards);
        }
    }
    if let Some(chips) = chips(s, k, layer) {
        deck = deck.child(chips);
    }
    let footer = session_footer(
        s,
        k,
        layer,
        s.selected.as_deref(),
        s.catalog.as_deref(),
        &s.diff_stat,
        None,
    );
    deck = deck.child(card.w_full()).child(footer);
    col()
        .key("composer")
        .w_full()
        .items_center()
        .px(if full_width {
            super::timeline::MULTI_TILE_FEED_PAD_X
        } else {
            16.0
        })
        .pt(if compact_tile { 4.0 } else { 6.0 })
        .pb(if compact_tile { 6.0 } else { 8.0 })
        .child(deck)
}

pub(super) fn session_pending_cards(
    s: &UiState,
    k: &Kit,
    look: &crate::theme::look::Look,
    asid: &str,
) -> Option<El> {
    let pending = super::parts::question::pending_forms(s, asid);
    let permissions = s
        .waiting_perms
        .get(asid)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if pending.is_empty() && permissions.is_empty() {
        return None;
    }
    let height = rune::memo::layout_with("main", |r| r[3] * 0.56)
        .unwrap_or(480.0)
        .clamp(180.0, 540.0);
    Some(
        col()
            .key("pending-questions")
            .motion(look.focus_fade())
            .w_full()
            .max_h(height)
            .gap(8.0)
            .children(permissions.iter().map(|request| {
                super::parts::approval::permission_card(s, k, request)
                    .key(format!("pending-permission-{}", request.id))
            }))
            .children(pending.into_iter().map(|form| {
                let card = super::parts::question::form_card(s, k, form)
                    .key(format!("pending-question-{}", form.id));
                if look.motion {
                    card.transition(
                        rune::Transition::opacity().combined(rune::Transition::offset(0.0, 6.0)),
                    )
                    .motion(look.focus_fade())
                } else {
                    card.motion(rune::Spring::NONE)
                }
            }))
            .scroll(rune::ScrollSpec {
                stick_bottom: false,
            })
            .scroll_bar(k),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_uses_native_default_and_only_follows_compatible_model_switches() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let catalog = std::sync::Arc::new(crate::hub::CatalogView {
            catalog: serde_json::from_value(serde_json::json!({
                "models":[
                    {"id":"one","provider_id":"p","name":"One","variants":[{"id":"deep"}]},
                    {"id":"two","provider_id":"p","name":"Two","variants":[{"id":"deep"}]},
                    {"id":"two","provider_id":"q","name":"Two","variants":[{"id":"quick"}]}
                ],
                "defaults":{"model":{"provider_id":"p","model_id":"one"}},
                "modes":[],"mcp":[]
            }))
            .unwrap(),
        });
        while rx.try_recv().is_ok() {}
        s.start_catalog = Some(catalog.clone());
        switch_effort(&mut s, Slot::Start, Some("deep".into()));
        let picked = s.start_model.as_ref().unwrap();
        assert_eq!(
            (picked.model_id.as_str(), picked.variant.as_deref()),
            ("one", Some("deep"))
        );
        assert!(rx.try_recv().is_err());
        crate::ui::test_state::session(&mut s);
        let sid = s.selected.clone().unwrap();
        s.sessions
            .iter_mut()
            .find(|i| i.asid.0 == sid)
            .unwrap()
            .model = None;
        s.catalog = Some(catalog);
        switch_effort(&mut s, Slot::Session, Some("deep".into()));
        let selected = s.current().unwrap().model.as_ref().unwrap();
        assert_eq!(
            (selected.model_id.as_str(), selected.variant.as_deref()),
            ("one", Some("deep"))
        );
        switch_model(&mut s, "p".into(), "two".into());
        assert_eq!(
            s.current()
                .unwrap()
                .model
                .as_ref()
                .unwrap()
                .variant
                .as_deref(),
            Some("deep")
        );
        switch_model(&mut s, "q".into(), "two".into());
        assert_eq!(s.current().unwrap().model.as_ref().unwrap().variant, None);
        switch_effort(&mut s, Slot::Session, Some("deep".into()));
        assert_eq!(s.current().unwrap().model.as_ref().unwrap().variant, None);
    }

    #[test]
    fn editing_a_steered_image_preserves_files_and_delivery_without_sending() {
        use crate::model::compose::{InboxItem, QueuedFile};
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("session".into());
        s.queue.push(InboxItem {
            id: "pending".into(),
            text: "Look at this image".into(),
            steer: true,
            files: vec![QueuedFile {
                path: "/uploads/image.png".into(),
                name: "image.png".into(),
                image: true,
                media_url: Some("/api/agent-images/ai_pending/preview".into()),
            }],
        });
        edit_queued(&mut s, "pending", "Look at this image".into());
        assert_eq!(s.draft.text, "[Image #1] Look at this image");
        assert!(has_image_pill(&s.draft, s.staged[0].draft_token.unwrap()));
        assert_eq!(s.staged.len(), 1);
        assert_eq!(s.staged[0].path, "/uploads/image.png");
        assert!(s.staged[0].image);
        assert!(s.queue.is_empty());
        let mut cancelled = false;
        while let Ok(command) = rx.try_recv() {
            match command {
                Command::Compose(ComposeCommand::InboxCancel { item, .. }) => {
                    assert_eq!(item, "pending");
                    cancelled = true;
                }
                Command::Compose(ComposeCommand::Submit { .. }) => {
                    panic!("editing must not submit")
                }
                _ => {}
            }
        }
        assert!(cancelled);
    }

    #[test]
    fn queued_and_steered_prompts_from_session_never_leak_to_home_chips() {
        use crate::model::compose::{InboxItem, StagedFile};
        use crate::ui::Mode;
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("session-1".into());
        s.queue.push(InboxItem {
            id: "pending-steer".into(),
            text: "Steer prompt".into(),
            steer: true,
            files: Vec::new(),
        });
        let k = Kit::neutral(true);
        let mut layer = Vec::new();

        // In session mode, chips displays the queued/steered items
        s.mode = Mode::Session;
        assert!(chips(&s, &k, &mut layer).is_some());

        // In Home mode, chips NEVER displays queued/steered items or staged files from background sessions
        s.staged.push(StagedFile {
            draft_token: None,
            path: "/path/to/session-file.txt".into(),
            name: "session-file.txt".into(),
            size: 12,
            image: false,
        });
        s.mode = Mode::Home;
        assert!(chips(&s, &k, &mut layer).is_none());

        // Adding staged files on Home (`start_staged`) displays only Home's staged files
        s.start_staged.push(StagedFile {
            draft_token: None,
            path: "/path/to/file.txt".into(),
            name: "file.txt".into(),
            size: 12,
            image: false,
        });
        assert!(chips(&s, &k, &mut layer).is_some());
    }

    #[test]
    fn clicking_queued_send_button_steers_item_immediately() {
        use crate::model::compose::InboxItem;
        use crate::ui::Mode;
        use rune::{Cx, Env, Runtime};

        fn view(s: &UiState, _: &mut Cx<UiState>) -> El {
            let k = Kit::neutral(true);
            let mut layer = Vec::new();
            let body = chips(s, &k, &mut layer).unwrap_or_else(el);
            rune_kit::root(el().w_full().h_full().center().child(body), layer)
        }

        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.mode = Mode::Session;
        s.selected = Some("session-1".into());
        s.queue.push(InboxItem {
            id: "q-42".into(),
            text: "Follow up right now".into(),
            steer: false,
            files: Vec::new(),
        });

        let mut rt = Runtime::new(s, view, (800.0, 400.0), Env::new(true, 1.0));
        for i in 0..10 {
            rt.frame(i as f64 / 60.0);
        }
        let (x, y) = rt
            .find("queued-send-q-42")
            .expect("queued send-now button must be rendered");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.3);

        assert!(
            rt.state.queue[0].steer,
            "clicking queued send-now should mark item as steer"
        );
        let mut steered = false;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Compose(ComposeCommand::InboxDelivery { asid, item, steer }) = cmd {
                assert_eq!(asid.0, "session-1");
                assert_eq!(item, "q-42");
                assert!(steer);
                steered = true;
            }
        }
        assert!(
            steered,
            "expected ComposeCommand::InboxDelivery(steer=true)"
        );
    }

    #[test]
    fn queued_chip_and_action_buttons_share_unified_height_with_images() {
        use crate::model::compose::{InboxItem, QueuedFile};
        use crate::ui::Mode;
        use rune::{Cx, Env, Runtime};

        fn view(s: &UiState, _: &mut Cx<UiState>) -> El {
            let k = Kit::neutral(true);
            let mut layer = Vec::new();
            let body = chips(s, &k, &mut layer).unwrap_or_else(el);
            rune_kit::root(el().w_full().h_full().center().child(body), layer)
        }

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.mode = Mode::Session;
        s.selected = Some("session-1".into());
        s.queue.push(InboxItem {
            id: "q-img".into(),
            text: "[Image #1] Steer message".into(),
            steer: true,
            files: vec![QueuedFile {
                name: "shot.jpg".into(),
                path: "/tmp/shot.jpg".into(),
                media_url: None,
                image: true,
            }],
        });

        let mut rt = Runtime::new(s, view, (800.0, 400.0), Env::new(true, 1.0));
        for i in 0..5 {
            rt.frame(i as f64 / 60.0);
        }
        let nodes = rt.elements();
        let rect = |key: &str| {
            nodes
                .iter()
                .find(|n| n.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("missing layout node {key}"))
                .rect
        };
        let pill_h = rect("queued-content-q-img")[3];
        let edit_h = rect("queued-edit-q-img")[3];
        let cancel_h = rect("queued-cancel-q-img")[3];

        assert!((pill_h - QUEUED_CHIP_H).abs() < 0.5, "pill h={pill_h}");
        assert!((edit_h - QUEUED_CHIP_H).abs() < 0.5, "edit h={edit_h}");
        assert!(
            (cancel_h - QUEUED_CHIP_H).abs() < 0.5,
            "cancel h={cancel_h}"
        );
        assert!(
            (pill_h - edit_h).abs() < 0.5 && (pill_h - cancel_h).abs() < 0.5,
            "left pill ({pill_h}) and right buttons ({edit_h}, {cancel_h}) must share the same height"
        );
    }

    #[test]
    fn composer_grows_and_shrinks_with_content_in_both_contexts() {
        use rune::{Env, Runtime};
        for context in ["home", "session"] {
            let (tx, _rx) = crate::ui::commands::channel();
            let mut s = UiState::new(tx);
            s.splash = None;
            if context == "home" {
                crate::ui::test_state::home(&mut s);
            } else {
                crate::ui::test_state::session(&mut s);
            }
            let slot = if context == "home" {
                Slot::Start
            } else {
                Slot::Session
            };
            let key = if slot == Slot::Start {
                "start-draft"
            } else {
                "draft"
            };
            *draft_of_mut(&mut s, slot) = fresh("");
            let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::new(true, 1.0));
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            let height = |rt: &Runtime<UiState>| {
                rt.elements()
                    .into_iter()
                    .find(|n| n.key.as_deref() == Some(key))
                    .unwrap()
                    .rect[3]
            };
            let initial = height(&rt);
            *draft_of_mut(&mut rt.state, slot) =
                fresh("one\ntwo\nthree\nfour\nfive\nsix\nseven\neight");
            rt.invalidate();
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            assert!(height(&rt) > initial + 40.0, "{context} did not grow");
            *draft_of_mut(&mut rt.state, slot) = fresh("");
            rt.invalidate();
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            assert!(
                (height(&rt) - initial).abs() < 1.0,
                "{context} did not shrink"
            );
        }
    }

    #[test]
    fn busy_send_follows_agent_native_default_and_omits_delivery_picker() {
        use rune::{Env, Runtime};
        for (agent_id, expected_echo) in [
            ("codex", crate::ui::echo::BusyDelivery::Steer),
            ("t3", crate::ui::echo::BusyDelivery::Queue),
        ] {
            let (tx, mut rx) = crate::ui::commands::channel();
            let mut state = UiState::new(tx);
            state.splash = None;
            crate::ui::test_state::session(&mut state);
            let asid = state.selected.clone().unwrap();
            if let Some(info) = state.sessions.iter_mut().find(|i| i.asid.0 == asid) {
                info.agent_id = agent_id.into();
            }
            state.draft = fresh("Follow-up while busy");
            let mut rt = Runtime::new(
                state,
                crate::ui::view,
                (1440.0, 1000.0),
                Env::new(true, 1.0),
            );
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            assert!(
                rt.elements()
                    .iter()
                    .all(|n| n.key.as_deref() != Some("composer-delivery")),
                "composer-delivery picker must not be rendered"
            );
            while rx.try_recv().is_ok() {}
            let click = |rt: &mut Runtime<UiState>, key: &str| {
                let node = rt
                    .elements()
                    .into_iter()
                    .find(|n| n.key.as_deref() == Some(key))
                    .unwrap();
                let (x, y) = (
                    node.rect[0] + node.rect[2] / 2.0,
                    node.rect[1] + node.rect[3] / 2.0,
                );
                rt.pointer_down(x, y);
                rt.pointer_up(x, y);
                for _ in 0..30 {
                    rt.frame(1.0 / 60.0);
                }
            };
            click(&mut rt, "send");
            let mut sent = Vec::new();
            while let Ok(command) = rx.try_recv() {
                if let Command::Compose(ComposeCommand::Submit { delivery, .. }) = command {
                    sent.push(delivery);
                }
            }
            assert_eq!(
                sent,
                vec![None],
                "wire delivery should be None so Gateway applies {agent_id}'s native default"
            );
            assert_eq!(rt.state.echoes_of(&asid)[0].delivery, Some(expected_echo));
            assert!(rt.state.draft.text.is_empty());
            click(&mut rt, "send");
            click(&mut rt, "stop");
            let mut interrupted = Vec::new();
            while let Ok(command) = rx.try_recv() {
                match command {
                    Command::Interrupt(target) => interrupted.push(target.0),
                    Command::Compose(ComposeCommand::Submit { .. }) => {
                        panic!("empty draft submitted")
                    }
                    _ => {}
                }
            }
            assert_eq!(interrupted, vec![asid]);
        }
    }

    #[test]
    fn default_enter_send_keeps_shift_enter_for_newlines() {
        use rune::{Env, Key, KeyEvent, Mods, Runtime};
        for name in ["home", "session"] {
            let (tx, mut rx) = crate::ui::commands::channel();
            let mut state = UiState::new(tx);
            state.splash = None;
            if name == "home" {
                crate::ui::test_state::home(&mut state);
            } else {
                crate::ui::test_state::session(&mut state);
            }
            let slot = if name == "home" {
                Slot::Start
            } else {
                Slot::Session
            };
            *draft_of_mut(&mut state, slot) = fresh("Keyboard check");
            let mut rt = Runtime::new(state, crate::ui::view, (1440.0, 900.0), Env::new(true, 1.0));
            rt.on_key = Some(crate::ui::on_key);
            rt.frame(0.0);
            rt.frame(0.02);
            while rx.try_recv().is_ok() {}
            rt.key(KeyEvent {
                key: Key::Enter,
                mods: Mods {
                    shift: true,
                    ..Default::default()
                },
            });
            rt.frame(0.02);
            assert!(draft_of(&rt.state, slot).text.contains('\n'));
            while let Ok(command) = rx.try_recv() {
                assert!(!matches!(
                    command,
                    Command::Compose(ComposeCommand::Submit { .. })
                ));
            }
            rt.key(KeyEvent {
                key: Key::Enter,
                mods: Mods::default(),
            });
            rt.frame(0.02);
            let mut submits = 0;
            while let Ok(command) = rx.try_recv() {
                if matches!(command, Command::Compose(ComposeCommand::Submit { .. })) {
                    submits += 1;
                }
            }
            assert_eq!(submits, 1, "configured Enter must send once on {name}");
        }
    }

    #[test]
    fn remapped_send_replaces_default_in_both_composers() {
        use rune::{Env, Key, KeyEvent, Mods, Runtime};
        for context in ["home", "session"] {
            let (tx, mut rx) = crate::ui::commands::channel();
            let mut s = UiState::new(tx);
            s.splash = None;
            if context == "home" {
                crate::ui::test_state::home(&mut s);
            } else {
                crate::ui::test_state::session(&mut s);
            }
            s.cfg.keymap.bindings.insert("send".into(), "alt+s".into());
            let slot = if context == "home" {
                Slot::Start
            } else {
                Slot::Session
            };
            *draft_of_mut(&mut s, slot) = fresh("Verify keyboard routing");
            let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::new(true, 1.0));
            rt.on_key = Some(crate::ui::on_key);
            rt.frame(0.0);
            rt.frame(0.02);
            while rx.try_recv().is_ok() {}
            let before = draft_of(&rt.state, slot).text.clone();
            rt.key(KeyEvent {
                key: Key::Enter,
                mods: Mods::default(),
            });
            rt.frame(0.02);
            assert_eq!(
                draft_of(&rt.state, slot).text.matches('\n').count(),
                before.matches('\n').count() + 1,
                "Enter must insert a newline on {context}"
            );
            while let Ok(command) = rx.try_recv() {
                assert!(!matches!(
                    command,
                    Command::Compose(ComposeCommand::Submit { .. })
                ));
            }
            rt.key(KeyEvent {
                key: Key::Enter,
                mods: Mods {
                    ctrl: !cfg!(target_os = "macos"),
                    cmd: cfg!(target_os = "macos"),
                    ..Default::default()
                },
            });
            rt.frame(0.04);
            while let Ok(command) = rx.try_recv() {
                assert!(
                    !matches!(command, Command::Compose(ComposeCommand::Submit { .. })),
                    "old send chord still submits on {context}"
                );
            }
            rt.key(KeyEvent {
                key: Key::Command('s'),
                mods: Mods {
                    alt: true,
                    ..Default::default()
                },
            });
            rt.frame(0.06);
            let mut submits = 0;
            while let Ok(command) = rx.try_recv() {
                if matches!(command, Command::Compose(ComposeCommand::Submit { .. })) {
                    submits += 1;
                }
            }
            assert_eq!(
                submits, 1,
                "custom send must submit exactly once on {context}"
            );
        }
    }

    #[test]
    fn inserting_multiple_images_paces_and_numbers_them() {
        let mut draft = TextEdit::new("Problem 1: ");
        draft.set_caret(draft.text.len());
        insert_image_pill(&mut draft, 101);
        draft.insert("Problem 2: ");
        insert_image_pill(&mut draft, 102);

        assert_eq!(draft.text, "Problem 1: [Image #1] Problem 2: [Image #2] ");
        let pills: Vec<_> = draft.pills().map(|(_, id)| id).collect();
        assert_eq!(pills, vec!["image:101", "image:102"]);
    }

    #[test]
    fn prompt_history_recall_and_escape_restore() {
        let (tx, _rx) = crate::ui::commands::channel();
        let mut s = UiState::new(tx);
        s.mode = crate::ui::Mode::Session;
        s.selected = Some("ses-a".into());
        s.record_prompt_history("echo hello");
        s.record_prompt_history("git status");

        s.draft.text = "my unfinished prompt".to_string();
        s.draft.set_caret(s.draft.text.len());

        // Up recalls "git status" and stashes "my unfinished prompt"
        assert!(s.prompt_history_prev());
        assert_eq!(s.draft.text, "git status");
        assert_eq!(
            s.prompt_history_stashes
                .get("ses-a")
                .map(|st| st.draft.text.as_str()),
            Some("my unfinished prompt")
        );

        // Up recalls "echo hello"
        assert!(s.prompt_history_prev());
        assert_eq!(s.draft.text, "echo hello");

        // Down goes back to "git status"
        assert!(s.prompt_history_next());
        assert_eq!(s.draft.text, "git status");

        // Escape restores stashed "my unfinished prompt"
        s.reset_prompt_history_cursor();
        assert_eq!(s.draft.text, "my unfinished prompt");
        assert!(s.active_prompt_history_cursor(Slot::Session).is_none());
        assert!(!s.prompt_history_stashes.contains_key("ses-a"));
    }

    #[test]
    fn prompt_history_is_isolated_per_session_and_restores_image_pills_and_attachments() {
        let (tx, _rx) = crate::ui::commands::channel();
        let mut s = UiState::new(tx);
        s.mode = crate::ui::Mode::Session;
        s.selected = Some("ses-img".into());

        // Stage an inline pilled image in Session "ses-img"
        let tok = 500;
        s.next_token = 501;
        s.staged.push(crate::model::compose::StagedFile {
            draft_token: Some(tok),
            path: "/uploads/shot1.png".into(),
            name: "shot1.png".into(),
            size: 1024,
            image: true,
        });
        insert_image_pill(&mut s.draft, tok);
        s.draft.insert("check layout bug");
        s.record_slot_prompt_history(Slot::Session, Some("ses-img"));

        // Clear draft as submit does
        s.draft = fresh("");
        s.staged.clear();

        // Switch to another session "ses-other": Up must NOT recall "ses-img"'s history!
        s.selected = Some("ses-other".into());
        assert!(!s.prompt_history_prev());
        assert_eq!(s.draft.text, "");
        assert!(s.staged.is_empty());

        // Switch back to "ses-img": Up recalls BOTH text, inline `[Image #1]` pill, AND staged image!
        s.selected = Some("ses-img".into());
        assert!(s.prompt_history_prev());
        assert_eq!(s.draft.text, "[Image #1] check layout bug");
        assert_eq!(s.staged.len(), 1);
        assert_eq!(s.staged[0].path, "/uploads/shot1.png");
        assert!(s.staged[0].image);
        let recalled_tok = s.staged[0].draft_token.expect("restored inline pill token");
        let pills: Vec<String> = s.draft.pills().map(|(_, id)| id.to_owned()).collect();
        assert_eq!(pills, vec![format!("image:{recalled_tok}")]);

        // Typing into the recalled prompt keeps the recalled text and image rather than reverting!
        s.draft.set_caret(s.draft.text.len());
        s.draft.insert(" now");
        on_draft_change(&mut s, Slot::Session);
        assert_eq!(s.draft.text, "[Image #1] check layout bug now");
        assert_eq!(s.staged.len(), 1);
    }

    #[test]
    fn attach_dropped_files_stages_files_and_inserts_image_pills() {
        let (tx, mut rx) = crate::ui::commands::channel();
        let mut s = UiState::new(tx);
        s.mode = crate::ui::Mode::Session;
        s.drop_hover = true;

        let files = vec![
            PathBuf::from("/tmp/test-screenshot.png"),
            PathBuf::from("/tmp/app.log"),
        ];

        attach_dropped_files(&mut s, &files);

        // drop_hover should be cleared
        assert!(!s.drop_hover);

        // Draft should contain pill for the image
        assert!(s.draft.text.contains("[Image #1]"));
        let pills: Vec<_> = s.draft.pills().map(|(_, id)| id).collect();
        assert_eq!(pills, vec!["image:1"]);

        // Staging commands should be sent over channel
        let mut staged_names = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Compose(ComposeCommand::Stage { name, .. }) = cmd {
                staged_names.push(name);
            }
        }
        assert_eq!(staged_names, vec!["test-screenshot.png", "app.log"]);
    }

    #[test]
    fn composer_double_click_word_and_triple_click_line_selection() {
        use rune::{Env, Runtime};

        let (tx, _rx) = crate::ui::commands::channel();
        let mut s = UiState::new(tx);
        s.splash = None;
        crate::ui::test_state::session(&mut s);
        s.draft = fresh("refactor dwindle layout\nand update tests");

        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.on_key = Some(crate::ui::on_key);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let draft = rt
            .elements()
            .into_iter()
            .find(|n| n.key.as_deref() == Some("draft"))
            .expect("draft node");
        // Click inside the first word ("refactor")
        let (x, y) = (draft.rect[0] + 18.0, draft.rect[1] + 16.0);

        // Single click places caret
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.draft.focused);
        assert_eq!(rt.state.draft.anchor, rt.state.draft.focus);

        // Second click within double-click interval selects the word "refactor"
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.draft.selected(), "refactor");

        // Third click within interval selects the whole first line
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        let line = rt.state.draft.selected();
        assert!(
            line.starts_with("refactor dwindle layout"),
            "triple-click should select the line, got {line:?}"
        );

        // bare_field clears blend_over so selection keeps full linear alpha
        let mut k = Kit::neutral(true);
        k.blend_over = Some(rune::Color {
            r: 0.05,
            g: 0.08,
            b: 0.07,
            a: 1.0,
        });
        let bare = bare_field(&k);
        assert!(bare.blend_over.is_none());
        assert!(bare.selection().a >= 0.29);
    }

    #[test]
    fn queue_deck_defaults_to_latest_item_and_stacks_background_cards_above_front() {
        use crate::model::compose::InboxItem;
        use rune::{Env, Runtime};

        let (tx, _rx) = crate::ui::commands::channel();
        let mut s = UiState::new(tx);
        s.splash = None;
        crate::ui::test_state::session(&mut s);
        s.composer_queue_page = None;
        s.composer_queue_expanded = false;
        s.queue = vec![
            InboxItem {
                id: "q1".into(),
                text: "First queued prompt".into(),
                steer: false,
                files: Vec::new(),
            },
            InboxItem {
                id: "q2".into(),
                text: "Second queued prompt".into(),
                steer: false,
                files: Vec::new(),
            },
            InboxItem {
                id: "q3".into(),
                text: "Latest queued prompt".into(),
                steer: false,
                files: Vec::new(),
            },
        ];

        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let nodes = rt.elements();
        let expand = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("queue-deck-expand"))
            .expect("queue-deck-expand button");
        assert!(
            expand.label.as_deref().is_some_and(|l| l.contains("3/3")),
            "expected default page to show 3/3, got {:?}",
            expand.label
        );

        let front = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("queued-row-q3"))
            .expect("latest queued item should be the front card");
        assert!(
            nodes
                .iter()
                .all(|n| n.key.as_deref() != Some("queued-row-q1")),
            "older queued item should not be front card by default"
        );

        let page1 = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("queue-page-1"))
            .expect("queue-page-1 background card");
        let page2 = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("queue-page-2"))
            .expect("queue-page-2 background card");

        // Background cards sit above the front card (smaller y / top) and recede narrower.
        assert!(
            page2.rect[1] < page1.rect[1] && page1.rect[1] < front.rect[1],
            "expected page2.top ({}) < page1.top ({}) < front.top ({})",
            page2.rect[1],
            page1.rect[1],
            front.rect[1]
        );
        assert!(
            page2.rect[2] < page1.rect[2] && page1.rect[2] < front.rect[2],
            "expected page2.width ({}) < page1.width ({}) < front.width ({})",
            page2.rect[2],
            page1.rect[2],
            front.rect[2]
        );
        assert!(
            page2.rect[0] > page1.rect[0] && page1.rect[0] > front.rect[0],
            "expected page2.left ({}) > page1.left ({}) > front.left ({})",
            page2.rect[0],
            page1.rect[0],
            front.rect[0]
        );
    }

    fn test_catalog() -> std::sync::Arc<crate::hub::CatalogView> {
        std::sync::Arc::new(crate::hub::CatalogView {
            catalog: serde_json::from_value(serde_json::json!({
                "models": [],
                "modes": [],
                "mcp": [],
                "commands": [
                    { "name": "/compact", "description": "Compact context", "template": "$ARGUMENTS" },
                    { "name": "COMPACT", "description": "Duplicate compact" },
                    { "name": "clear", "description": "Clear session" }
                ],
                "skills": [
                    { "id": "review", "name": "Review", "description": "Code review", "slash": true },
                    { "id": "triage", "name": "Triage", "description": "Bug triage", "slash": false }
                ]
            }))
            .expect("catalog"),
        })
    }

    fn test_peer(
        id: &str,
        name: &str,
        reachable: bool,
        revoked: bool,
        current: bool,
    ) -> crate::hub::PeerMention {
        crate::hub::PeerMention {
            server_id: id.into(),
            name: name.into(),
            reachable,
            revoked,
            current,
            url: None,
            machine_id: if id == "self" {
                Some("srv-self".into())
            } else {
                Some(id.into())
            },
        }
    }

    fn test_agent(
        id: &str,
        slash_commands: bool,
        skills: bool,
        file_mentions: bool,
        computer_tools: bool,
    ) -> muqun_gateway::platform::discovery::AgentDiscoveryInfo {
        let mut extra = std::collections::BTreeMap::new();
        extra.insert("fileMentions".into(), serde_json::json!(file_mentions));
        extra.insert("computerTools".into(), serde_json::json!(computer_tools));
        muqun_gateway::platform::discovery::AgentDiscoveryInfo {
            id: id.into(),
            name: id.into(),
            kind: id.into(),
            status: muqun_gateway::platform::discovery::AgentAvailability::Connected,
            enabled: true,
            endpoint: None,
            version: None,
            reason: None,
            models: Vec::new(),
            modes: Vec::new(),
            features: muqun_gateway::platform::discovery::AgentFeatures {
                streaming: true,
                reasoning_effort: false,
                model_selection: true,
                tool_approvals: true,
                worktrees: false,
                revert: false,
                staged_revert: false,
                inbox: true,
                modes: false,
                skills,
                slash_commands,
                compaction: false,
                background_shells: false,
                attachments: true,
                attachments_by_path: false,
                prompt_suggestions: false,
                extra,
            },
        }
    }

    #[test]
    fn skill_submit_defers_args_toast_and_preserves_rich_draft_on_clear() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("ses-1".into());
        s.mode = crate::ui::Mode::Session;
        s.catalog = Some(test_catalog());
        s.mention_file_tokens.push("src/main.rs".into());
        s.draft = fresh("$review extra args");
        while rx.try_recv().is_ok() {}

        submit_session(&mut s);

        // Must NOT toast "Skill started" before acceptance.
        assert!(
            s.toasts.iter().all(|t| t.title != "Skill started"),
            "skill toast must wait for acceptance"
        );
        let token = s.pending_submit.expect("pending submit").0;
        let cmd = std::iter::from_fn(|| rx.try_recv().ok())
            .find(|c| matches!(c, Command::Compose(ComposeCommand::Submit { .. })))
            .expect("submit command");
        assert!(matches!(
            cmd,
            Command::Compose(ComposeCommand::Submit {
                deliver: Deliver::Skill { ref name, ref args },
                ..
            }) if name == "review" && args == "extra args"
        ));

        // Failure keeps draft and does not toast "Skill started".
        s.on_composer(crate::model::compose::ComposerUpdate::Submitted { token, ok: false });
        assert_eq!(s.draft.text, "$review extra args");
        assert!(s.toasts.iter().all(|t| t.title != "Skill started"));

        // Re-submit and succeed: clears draft with rich mode intact and toasts args.
        submit_session(&mut s);
        let token2 = s.pending_submit.expect("pending submit 2").0;
        s.on_composer(crate::model::compose::ComposerUpdate::Submitted {
            token: token2,
            ok: true,
        });
        assert!(s.draft.text.is_empty());
        assert!(s.mention_file_tokens.is_empty());
        assert!(s.toasts.iter().any(|t| t.title == "Skill started"));

        // Rich mode must survive: inserting a pill still records a pill mark.
        s.draft.insert_pill("computer:mini", "@mini");
        assert!(s.draft.pills().any(|(_, id)| id == "computer:mini"));
    }

    #[test]
    fn in_flight_command_success_does_not_clobber_edited_draft() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("ses-1".into());
        s.mode = crate::ui::Mode::Session;
        s.catalog = Some(test_catalog());
        s.draft = fresh("/clear");

        submit_session(&mut s);
        let token = s.pending_submit.expect("pending submit").0;
        // User starts typing something else before the command returns.
        s.draft = fresh("next question");
        s.on_composer(crate::model::compose::ComposerUpdate::Submitted { token, ok: true });
        assert_eq!(s.draft.text, "next question");
    }

    #[test]
    fn prefix_computer_name_stays_editable_until_whitespace() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.mode = crate::ui::Mode::Home;
        s.peers = vec![
            test_peer("srv-mac", "mac", true, false, false),
            test_peer("srv-mini", "mac-mini", true, false, false),
        ];
        s.start_draft = fresh("@mac");
        s.start_draft.set_caret(4);
        on_draft_change(&mut s, Slot::Start);
        // Caret at end of `@mac` without space: NOT turned into an atomic pill yet.
        assert_eq!(s.start_draft.pills().count(), 0);

        // User continues typing `-mini ` -> turns `@mac-mini` into a pill.
        s.start_draft.insert("-mini ");
        on_draft_change(&mut s, Slot::Start);
        let pills: Vec<_> = s.start_draft.pills().map(|(_, id)| id).collect();
        assert_eq!(pills, vec!["computer:mac-mini"]);
    }

    #[test]
    fn mention_computers_excludes_unlinked_profiles_and_sends_computer_ids() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("ses-1".into());
        s.mode = crate::ui::Mode::Session;
        s.peers = vec![
            test_peer("self", "studio", true, false, true),
            test_peer("srv-mini", "mini", true, false, false),
            test_peer("srv-rev", "revoked", false, true, false),
        ];
        // Paired in cfg.computers, but NOT linked in s.peers.
        s.cfg.computers.insert(
            "srv-unlinked".into(),
            crate::config::ComputerProfile {
                name: "unlinked-box".into(),
                url: Some("https://unlinked.local".into()),
                ..Default::default()
            },
        );

        let offered = mention_computers(&s, Slot::Session);
        let names: Vec<_> = offered.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["mini", "revoked"]);

        // Revoked computer shows disabled row with App's revoked label and blocks send.
        s.draft = fresh("@rev");
        s.draft.set_caret(4);
        let PopupState::Open { rows, .. } = mention_popup(&s, Slot::Session) else {
            panic!("expected mention popup");
        };
        let rev_row = rows
            .iter()
            .find(|r| r.id == "p:revoked")
            .expect("revoked row");
        assert!(rev_row.disabled);
        assert!(rev_row.description.contains("revoked") || rev_row.description.contains("Link"));

        while rx.try_recv().is_ok() {}
        s.draft = fresh("check @revoked");
        submit_session(&mut s);
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .all(|c| !matches!(c, Command::Compose(ComposeCommand::Submit { .. }))),
            "revoked computer must block send"
        );
        assert_eq!(s.draft.text, "check @revoked");

        // Reachable linked peer resolves into `computer_ids`.
        s.draft = fresh("check @mini");
        submit_session(&mut s);
        let cmd = std::iter::from_fn(|| rx.try_recv().ok())
            .find(|c| matches!(c, Command::Compose(ComposeCommand::Submit { .. })))
            .expect("submit command");
        assert!(matches!(
            cmd,
            Command::Compose(ComposeCommand::Submit {
                ref computer_ids,
                ..
            }) if computer_ids == &vec!["srv-mini".to_string()]
        ));
    }

    #[test]
    fn scoped_credential_agents_keep_computer_mentions_when_shared_runtime_withheld() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("ses-claude".into());
        s.mode = crate::ui::Mode::Session;
        s.sessions.push(
            serde_json::from_value(serde_json::json!({
                "asid": "ses-claude",
                "agent_id": "claude",
                "title": "Shepherd Lead",
                "status": "idle",
                "updated_ms": 1,
            }))
            .unwrap(),
        );
        let mut claude = test_agent("claude", true, true, true, false);
        claude.status = muqun_gateway::platform::discovery::AgentAvailability::Reachable;
        claude
            .features
            .extra
            .insert("scopedSessionCredentials".into(), serde_json::json!(true));
        let mut unconfigured = test_agent("copilot", false, false, false, false);
        unconfigured.status = muqun_gateway::platform::discovery::AgentAvailability::Unconfigured;
        unconfigured
            .features
            .extra
            .insert("scopedSessionCredentials".into(), serde_json::json!(true));
        s.agents = vec![claude, unconfigured];
        s.peers = vec![
            test_peer("self", "osk", true, false, true),
            test_peer("srv-mini", "mini", true, false, false),
        ];

        // 1. Reachable scoped agent still offers `@mini` in `@` mentions even when
        //    an older Gateway reports `computerTools: false`.
        let offered = mention_computers(&s, Slot::Session);
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].name, "mini");

        // 2. Unconfigured agent does NOT offer computer mentions on Home.
        s.start_agent = "copilot".into();
        assert!(mention_computers(&s, Slot::Start).is_empty());

        // 3. Direct `/prompt` submission suppresses legacy `computer_ids` only while
        //    `computerTools: false`, then passes `computer_ids` once `computerTools: true`.
        while rx.try_recv().is_ok() {}
        s.draft = fresh("check @mini");
        submit_session(&mut s);
        let cmd = std::iter::from_fn(|| rx.try_recv().ok())
            .find(|c| matches!(c, Command::Compose(ComposeCommand::Submit { .. })))
            .expect("submit command");
        assert!(matches!(
            cmd,
            Command::Compose(ComposeCommand::Submit {
                ref computer_ids,
                ..
            }) if computer_ids.is_empty()
        ));

        s.agents[0]
            .features
            .extra
            .insert("computerTools".into(), serde_json::json!(true));
        s.draft = fresh("check @mini");
        submit_session(&mut s);
        let cmd = std::iter::from_fn(|| rx.try_recv().ok())
            .find(|c| matches!(c, Command::Compose(ComposeCommand::Submit { .. })))
            .expect("submit command");
        assert!(matches!(
            cmd,
            Command::Compose(ComposeCommand::Submit {
                ref computer_ids,
                ..
            }) if computer_ids == &vec!["srv-mini".to_string()]
        ));
    }

    #[test]
    fn start_slash_and_skill_do_not_echo_or_clear_before_acceptance() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.mode = crate::ui::Mode::Home;
        s.start_agent = "codex".into();
        s.start_catalog = Some(test_catalog());
        s.start_draft = fresh("$review focus");
        while rx.try_recv().is_ok() {}

        crate::ui::home::submit_start(&mut s);

        let pending_asid = s.pending_start.as_ref().expect("pending start").0.clone();
        assert!(
            s.echoes_of(&pending_asid).is_empty(),
            "skill submit from Home must not create a fake chat echo bubble"
        );
        assert_eq!(s.start_draft.text, "$review focus");
        let cmd = std::iter::from_fn(|| rx.try_recv().ok())
            .find(|c| matches!(c, Command::Compose(ComposeCommand::Submit { .. })))
            .expect("submit command");
        assert!(matches!(
            cmd,
            Command::Compose(ComposeCommand::Submit {
                deliver: Deliver::Skill { ref name, .. },
                ..
            }) if name == "review"
        ));
    }

    #[test]
    fn capability_gates_dedup_hint_stale_files_and_caret_step() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.mode = crate::ui::Mode::Home;
        s.start_agent = "codex".into();
        s.start_catalog = Some(test_catalog());
        s.agents = vec![test_agent("codex", true, true, false, false)];
        s.peers = vec![test_peer("srv-mini", "mini", true, false, false)];

        // Slash trigger deduplicates case-insensitively and separates hint from description.
        let trigger = slash_trigger(&s, Slot::Start);
        assert_eq!(trigger.items.len(), 2);
        let compact = &trigger.items[0];
        assert_eq!(compact.row.label, "/compact");
        assert_eq!(compact.row.hint, "…");
        assert_eq!(compact.row.description, "Compact context");
        assert!(!compact.search.iter().any(|f| f.contains('…')));

        // fileMentions=false suppresses FindFiles and file rows; computerTools=false suppresses computers.
        while rx.try_recv().is_ok() {}
        s.start_draft = fresh("@src");
        s.start_draft.set_caret(4);
        on_draft_change(&mut s, Slot::Start);
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .all(|c| !matches!(c, Command::Compose(ComposeCommand::FindFiles { .. }))),
            "FindFiles must not fire when fileMentions=false"
        );
        s.file_hits.push(crate::model::compose::FileHit {
            path: "src/main.rs".into(),
            name: "main.rs".into(),
            kind: "file".into(),
        });
        assert!(!mention_popup(&s, Slot::Start).open());

        // Stale file search results from an older generation are ignored.
        let stale_gen = s.file_search_generation.wrapping_sub(1);
        s.file_hits.clear();
        s.on_composer(crate::model::compose::ComposerUpdate::Files {
            generation: stale_gen,
            hits: vec![crate::model::compose::FileHit {
                path: "stale.rs".into(),
                name: "stale.rs".into(),
                kind: "file".into(),
            }],
        });
        assert!(s.file_hits.is_empty());

        // apply_pick advances caret past an existing trailing space without duplicating it.
        s.start_draft = fresh("/co rest");
        s.start_draft.set_caret(3);
        let q = crate::model::composer_popup::PopupQuery {
            start: 0,
            end: 3,
            text: "/co".into(),
            term: "co".into(),
        };
        apply_pick(&mut s, Slot::Start, &q, "/compact", PickKind::Plain);
        assert_eq!(s.start_draft.text, "/compact rest");
        assert_eq!(draft_caret(&s.start_draft), "/compact ".len());
    }

    #[test]
    fn codex_staged_model_survives_interim_updates_until_next_turn_starts_or_fails() {
        use muqun_gateway::agents::{
            AgentDomainEvent, AgentSessionInfo, AgentSessionStatus, ModelRef,
        };

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let old_model = ModelRef {
            provider_id: "openai".into(),
            model_id: "gpt-6.2-sol".into(),
            variant: Some("low".into()),
        };
        let staged_model = ModelRef {
            provider_id: "openai".into(),
            model_id: "gpt-5.4".into(),
            variant: Some("high".into()),
        };
        let normalized_model = ModelRef {
            provider_id: "openai".into(),
            model_id: "gpt-5.4".into(),
            variant: Some("medium".into()),
        };
        let mut base_info: AgentSessionInfo = serde_json::from_value(serde_json::json!({
            "asid": "codex-1",
            "agent_id": "codex",
            "title": "Codex Session",
            "directory": "/tmp",
            "status": "busy",
            "updated_ms": 1
        }))
        .unwrap();
        base_info.model = Some(old_model.clone());
        s.sessions.push(base_info.clone());
        s.selected = Some("codex-1".into());

        // Switch model mid-turn on Codex.
        apply_session_model(&mut s, "codex-1".into(), staged_model.clone());
        assert_eq!(
            s.session_by_id("codex-1").unwrap().model.as_ref(),
            Some(&staged_model)
        );

        // Interim SessionUpdated carrying the previous turn's model must not snap back.
        s.apply_event(AgentDomainEvent::SessionUpdated {
            asid: AgentSessionId("codex-1".into()),
            info: Box::new(base_info.clone()),
            seq: 2,
        });
        assert_eq!(
            s.session_by_id("codex-1").unwrap().model.as_ref(),
            Some(&staged_model)
        );

        // Turn 1 ends (Busy -> Idle): staged selection still waits for Turn 2.
        s.apply_event(AgentDomainEvent::StatusChanged {
            asid: AgentSessionId("codex-1".into()),
            status: AgentSessionStatus::Idle,
            error: None,
            seq: 3,
        });
        s.apply_event(AgentDomainEvent::SessionUpdated {
            asid: AgentSessionId("codex-1".into()),
            info: Box::new(AgentSessionInfo {
                status: AgentSessionStatus::Idle,
                ..base_info.clone()
            }),
            seq: 4,
        });
        assert_eq!(
            s.session_by_id("codex-1").unwrap().model.as_ref(),
            Some(&staged_model)
        );

        // Turn 2 starts (Idle -> Busy): staged override yields to Turn 2's authoritative snapshot.
        s.apply_event(AgentDomainEvent::StatusChanged {
            asid: AgentSessionId("codex-1".into()),
            status: AgentSessionStatus::Busy,
            error: None,
            seq: 5,
        });
        s.apply_event(AgentDomainEvent::SessionUpdated {
            asid: AgentSessionId("codex-1".into()),
            info: Box::new(AgentSessionInfo {
                model: Some(normalized_model.clone()),
                status: AgentSessionStatus::Busy,
                ..base_info.clone()
            }),
            seq: 6,
        });
        assert_eq!(
            s.session_by_id("codex-1").unwrap().model.as_ref(),
            Some(&normalized_model)
        );

        // Failed model switch clears staged override so rollback snapshot wins.
        apply_session_model(&mut s, "codex-1".into(), staged_model);
        s.on_composer(crate::model::compose::ComposerUpdate::ModelSwitchFailed(
            AgentSessionId("codex-1".into()),
        ));
        s.apply_event(AgentDomainEvent::SessionUpdated {
            asid: AgentSessionId("codex-1".into()),
            info: Box::new(base_info),
            seq: 7,
        });
        assert_eq!(
            s.session_by_id("codex-1").unwrap().model.as_ref(),
            Some(&old_model)
        );
    }

    #[test]
    fn prompt_suggestion_shows_and_accepts_via_tab_or_button_while_idle_or_busy_without_sending() {
        use muqun_gateway::agents::{AgentSessionInfo, AgentSessionStatus};

        for status in [AgentSessionStatus::Idle, AgentSessionStatus::Busy] {
            let (tx, mut rx) = crate::model::commands::channel();
            let mut s = UiState::new(tx);
            let mut info: AgentSessionInfo = serde_json::from_value(serde_json::json!({
                "asid": "ses-suggest",
                "agent_id": "claude",
                "title": "Claude Session",
                "directory": "/tmp",
                "status": "idle",
                "prompt_suggestion": "Run cargo test --workspace",
                "updated_ms": 10
            }))
            .unwrap();
            info.status = status;
            s.sessions.push(info);
            s.splash = None;
            s.selected = Some("ses-suggest".into());
            s.mode = crate::ui::Mode::Session;
            s.draft = fresh("");
            while rx.try_recv().is_ok() {}

            // 1. Suggestion is active while draft & attachments are empty, even when Busy!
            assert_eq!(
                active_prompt_suggestion(&s),
                Some("Run cargo test --workspace")
            );

            // 2. Render headless UI: `accept-suggestion` button is mounted instead of `send`.
            let mut rt = rune::Runtime::new(
                s,
                crate::ui::view,
                (1280.0, 800.0),
                rune::Env::new(true, 1.0),
            );
            rt.frame(0.0);
            let (btn_rect, _) = rt
                .presented("accept-suggestion")
                .expect("accept-suggestion button must be rendered when empty with suggestion");
            assert!(
                rt.presented("send").is_none(),
                "send button must yield to accept-suggestion while empty"
            );

            // 3. Clicking `accept-suggestion` fills editable text into draft and does NOT submit!
            let cx = btn_rect[0] + btn_rect[2] * 0.5;
            let cy = btn_rect[1] + btn_rect[3] * 0.5;
            rt.pointer_move(cx, cy);
            rt.pointer_down(cx, cy);
            rt.pointer_up(cx, cy);
            rt.frame(1.0 / 60.0);

            assert_eq!(rt.state.draft.text, "Run cargo test --workspace");
            assert!(rt.state.draft.focused);
            assert_eq!(active_prompt_suggestion(&rt.state), None);
            assert!(
                rt.presented("send").is_some(),
                "once filled, button immediately reverts to normal Send"
            );
            assert!(
                std::iter::from_fn(|| rx.try_recv().ok())
                    .all(|c| !matches!(c, Command::Compose(ComposeCommand::Submit { .. }))),
                "accepting suggestion must never auto-submit"
            );

            // 4. Clearing draft brings suggestion back; pressing Tab fills it into draft without sending!
            rt.state.draft = fresh("");
            rt.frame(2.0 / 60.0);
            assert!(rt.presented("accept-suggestion").is_some());
            rt.key(rune::Key::Tab.into());
            rt.frame(3.0 / 60.0);
            assert_eq!(rt.state.draft.text, "Run cargo test --workspace");
            assert!(rt.presented("send").is_some());
            assert!(
                std::iter::from_fn(|| rx.try_recv().ok())
                    .all(|c| !matches!(c, Command::Compose(ComposeCommand::Submit { .. }))),
                "Tab acceptance must never auto-submit"
            );
        }
    }

    #[test]
    fn home_mentions_share_candidates_and_send_to_the_selected_recipient() {
        for recipient in ["agent", "session"] {
            let (tx, mut rx) = crate::model::commands::channel();
            let mut s = UiState::new(tx);
            crate::ui::test_state::split(&mut s);
            s.mode = crate::ui::Mode::Home;
            s.start_agent = "claude".into();
            s.agents = vec![
                test_agent("claude", true, true, true, true),
                test_agent("codex", true, true, true, true),
            ];
            s.start_draft = fresh("@");
            s.start_draft.set_caret(1);
            let data = mention_popup_groups(&s, Slot::Start).unwrap();
            assert!(data.tabs.iter().any(|tab| tab.tab == MentionTab::Agents));
            assert!(data.tabs.iter().any(|tab| tab.tab == MentionTab::Sessions));
            let row = if recipient == "agent" {
                data.tabs
                    .iter()
                    .find(|tab| tab.tab == MentionTab::Agents)
                    .unwrap()
                    .rows
                    .iter()
                    .find(|row| row.id == "a:codex")
                    .unwrap()
            } else {
                data.tabs
                    .iter()
                    .find(|tab| tab.tab == MentionTab::Sessions)
                    .unwrap()
                    .rows
                    .first()
                    .unwrap()
            };
            let expected = if recipient == "session" {
                row.id
                    .strip_prefix("ss:")
                    .unwrap()
                    .split('|')
                    .next()
                    .unwrap()
                    .to_string()
            } else {
                String::new()
            };
            choose(&mut s, Slot::Start, &data.query, &row.id);
            assert_eq!(s.start_draft.pills().count(), 1);
            s.start_draft.insert("inspect the changes");
            while rx.try_recv().is_ok() {}
            super::super::home::submit_start(&mut s);
            let command = std::iter::from_fn(|| rx.try_recv().ok())
                .find(|cmd| matches!(cmd, Command::Compose(ComposeCommand::Submit { .. })))
                .expect("one submission");
            let Command::Compose(ComposeCommand::Submit {
                target,
                deliver,
                token,
                ..
            }) = command
            else {
                unreachable!()
            };
            assert!(
                matches!(deliver, Deliver::Prompt(ref words) if words == "inspect the changes")
            );
            match target {
                Target::New { agent, model, .. } => {
                    assert_eq!(recipient, "agent");
                    assert_eq!(agent, "codex");
                    assert!(model.is_none());
                }
                Target::Session(asid) => {
                    assert_eq!(recipient, "session");
                    assert_eq!(asid.0, expected);
                }
            }
            s.draft = fresh("keep the existing session draft");
            s.on_composer(crate::model::compose::ComposerUpdate::Submitted { token, ok: true });
            assert_eq!(s.draft.text, "keep the existing session draft");
            assert!(s.start_draft.text.is_empty());
        }
    }

    #[test]
    fn mention_popup_groups_agents_and_sessions_and_dispatches_handoff_switching_pane() {
        use muqun_gateway::agents::AgentSessionInfo;

        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.agents = vec![
            test_agent("claude", true, true, true, true),
            test_agent("codex", true, true, true, true),
        ];
        let src: AgentSessionInfo = serde_json::from_value(serde_json::json!({
            "asid": "ses-claude-1",
            "agent_id": "claude",
            "title": "Design auth flow",
            "directory": "/work/repo",
            "status": "idle",
            "updated_ms": 100
        }))
        .unwrap();
        let sibling: AgentSessionInfo = serde_json::from_value(serde_json::json!({
            "asid": "ses-codex-2",
            "agent_id": "codex",
            "title": "Write auth tests",
            "directory": "/work/repo",
            "status": "idle",
            "updated_ms": 90
        }))
        .unwrap();
        s.sessions = vec![src, sibling.clone()];
        s.selected = Some("ses-claude-1".into());
        s.mode = crate::ui::Mode::Session;
        while rx.try_recv().is_ok() {}

        // 1. Typing `@` opens tabbed popup defaulting to Agents ("a:codex"), and switching to Sessions tab shows ("ss:ses-codex-2|...") with session title.
        s.draft = fresh("@");
        s.draft.set_caret(1);
        let PopupState::Open { query, rows } = mention_popup(&s, Slot::Session) else {
            panic!("expected mention popup to open");
        };
        let codex_idx = rows
            .iter()
            .position(|r| r.id == "a:codex")
            .expect("other agent listed");
        let claude_idx = rows
            .iter()
            .position(|r| r.id == "a:claude")
            .expect("current session's own agent also listed for sub-session handoff");
        assert!(
            codex_idx < claude_idx,
            "other usable agents sort ahead of current session's own agent"
        );

        // Quota-exhausted (`0%`) configured agents must remain visible in `@` Agents.
        s.account_limits.insert(
            "codex".into(),
            Some(serde_json::json!({
                "status": "available",
                "limits": [{ "remaining_pct": 0.0 }]
            })),
        );
        let PopupState::Open {
            rows: exhausted_rows,
            ..
        } = mention_popup(&s, Slot::Session)
        else {
            panic!("expected mention popup with exhausted agent");
        };
        assert!(
            exhausted_rows.iter().any(|r| r.id == "a:codex"),
            "configured enabled agent with 0% quota must still appear in @ Agents"
        );
        s.mention_tab = MentionTab::Sessions;
        let PopupState::Open {
            rows: session_rows, ..
        } = mention_popup(&s, Slot::Session)
        else {
            panic!("expected sessions tab to open");
        };
        let srow = session_rows
            .iter()
            .find(|r| r.id.starts_with("ss:ses-codex-2|"))
            .expect("sibling session row");
        assert_eq!(srow.label, "Write auth tests");
        let session_row = srow.id.clone();
        s.mention_tab = MentionTab::Agents;

        // 2. Picking `@codex` inserts an `agent:codex` pill; submitting sends `ComposeCommand::Handoff`!
        choose(&mut s, Slot::Session, &query, "a:codex");
        s.draft.insert("implement rotation lock");
        submit_session(&mut s);

        let mut handoff_token = None;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Compose(ComposeCommand::Handoff {
                token,
                source,
                target,
                text,
                ..
            }) = cmd
            {
                assert_eq!(source.0, "ses-claude-1");
                assert_eq!(
                    target,
                    crate::hub::HandoffTarget::Agent {
                        agent_id: "codex".into(),
                        directory: Some("/work/repo".into()),
                        model: None,
                    }
                );
                assert_eq!(text, "implement rotation lock");
                handoff_token = Some(token);
            }
        }
        let token = handoff_token.expect("expected ComposeCommand::Handoff for @agent");

        // Receipt switches active pane directly to the newly created Codex session!
        let created_codex: AgentSessionInfo = serde_json::from_value(serde_json::json!({
            "asid": "ses-codex-new",
            "agent_id": "codex",
            "title": "implement rotation lock",
            "directory": "/work/repo",
            "status": "busy",
            "updated_ms": 200
        }))
        .unwrap();
        s.apply_updates(vec![crate::model::inbox::Update::Composer(Box::new(
            crate::model::compose::ComposerUpdate::HandedOff {
                token,
                source_asid: "ses-claude-1".into(),
                result: Ok(Box::new(crate::hub::HandoffReceipt {
                    created: true,
                    source_asid: "ses-claude-1".into(),
                    target_asid: "ses-codex-new".into(),
                    target_agent_id: "codex".into(),
                    target_session: created_codex,
                })),
            },
        ))]);
        assert_eq!(s.selected.as_deref(), Some("ses-codex-new"));

        // 3. Switching back to `ses-claude-1` and picking an existing `@session` on Sessions tab dispatches Session handoff!
        s.open_session_current("ses-claude-1");
        while rx.try_recv().is_ok() {}
        s.draft = fresh("@");
        s.draft.set_caret(1);
        s.mention_tab = MentionTab::Sessions;
        let PopupState::Open { query: q2, .. } = mention_popup(&s, Slot::Session) else {
            panic!("expected mention popup");
        };
        choose(&mut s, Slot::Session, &q2, &session_row);
        s.draft.insert("add edge-case tests");
        submit_session(&mut s);

        let mut saw_session_handoff = false;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Compose(ComposeCommand::Handoff {
                source,
                target,
                text,
                ..
            }) = cmd
            {
                assert_eq!(source.0, "ses-claude-1");
                assert_eq!(
                    target,
                    crate::hub::HandoffTarget::Session(AgentSessionId("ses-codex-2".into()))
                );
                assert_eq!(text, "add edge-case tests");
                saw_session_handoff = true;
            }
        }
        assert!(
            saw_session_handoff,
            "expected ComposeCommand::Handoff for @session"
        );
    }

    #[test]
    fn mention_popup_paginates_and_searches_sessions_and_files_without_computers_search() {
        use crate::model::compose::FileHit;
        use muqun_gateway::agents::AgentSessionInfo;

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.splash = None;
        s.agents = vec![
            test_agent("claude", true, true, true, true),
            test_agent("codex", true, true, true, true),
        ];
        s.peers = vec![test_peer("srv-mini", "mini", true, false, false)];

        let mut sessions: Vec<AgentSessionInfo> = Vec::new();
        sessions.push(
            serde_json::from_value(serde_json::json!({
                "asid": "ses-current",
                "agent_id": "claude",
                "title": "Current work",
                "directory": "/work/repo",
                "status": "idle",
                "updated_ms": 1000
            }))
            .unwrap(),
        );
        for idx in 1..=15 {
            sessions.push(
                serde_json::from_value(serde_json::json!({
                    "asid": format!("ses-{idx:02}"),
                    "agent_id": "codex",
                    "title": format!("Feature task {idx:02}"),
                    "directory": "/work/repo",
                    "status": "idle",
                    "updated_ms": 900 - idx
                }))
                .unwrap(),
            );
        }
        s.sessions = sessions;
        s.selected = Some("ses-current".into());
        s.mode = crate::ui::Mode::Session;
        s.file_hits = (1..=11)
            .map(|i| FileHit {
                path: format!("src/mod_{i:02}.rs"),
                name: format!("mod_{i:02}.rs"),
                kind: "text".into(),
            })
            .collect();

        s.draft = fresh("@");
        s.draft.set_caret(1);

        // Agents & Computers tabs never paginate.
        let data = mention_popup_groups(&s, Slot::Session).expect("mention data");
        let agents_group = data
            .tabs
            .iter()
            .find(|g| g.tab == MentionTab::Agents)
            .expect("agents tab");
        assert!(agents_group.page_info.is_none());
        let computers_group = data
            .tabs
            .iter()
            .find(|g| g.tab == MentionTab::Computers)
            .expect("computers tab");
        assert!(computers_group.page_info.is_none());

        // Sessions tab paginates 15 items at 10 per page (page 0: 1–10 / 15, page 1: 11–15 / 15).
        s.mention_tab = MentionTab::Sessions;
        let data_p0 = mention_popup_groups(&s, Slot::Session).expect("sessions page 0");
        let sessions_p0 = data_p0
            .tabs
            .iter()
            .find(|g| g.tab == MentionTab::Sessions)
            .unwrap();
        assert_eq!(sessions_p0.rows.len(), 10);
        let p0_info = sessions_p0.page_info.as_ref().expect("sessions pagination");
        assert_eq!(p0_info.page, 0);
        assert!(!p0_info.has_prev);
        assert!(p0_info.has_next);
        assert_eq!(p0_info.summary, "1–10 / 15");

        s.mention_session_page = 1;
        let data_p1 = mention_popup_groups(&s, Slot::Session).expect("sessions page 1");
        let sessions_p1 = data_p1
            .tabs
            .iter()
            .find(|g| g.tab == MentionTab::Sessions)
            .unwrap();
        assert_eq!(sessions_p1.rows.len(), 5);
        let p1_info = sessions_p1
            .page_info
            .as_ref()
            .expect("sessions page 1 info");
        assert_eq!(p1_info.page, 1);
        assert!(p1_info.has_prev);
        assert!(!p1_info.has_next);
        assert_eq!(p1_info.summary, "11–15 / 15");

        // Searching inside Sessions filters only Sessions and keeps tab open on 0 matches.
        s.mention_session_page = 0;
        s.mention_session_search = fresh("Feature task 14");
        let filtered = mention_popup_groups(&s, Slot::Session).unwrap();
        let filtered_sessions = filtered
            .tabs
            .iter()
            .find(|g| g.tab == MentionTab::Sessions)
            .unwrap();
        assert_eq!(filtered_sessions.rows.len(), 1);
        assert_eq!(filtered_sessions.rows[0].label, "Feature task 14");

        s.mention_session_search = fresh("no-such-session-needle");
        let empty_filtered = mention_popup_groups(&s, Slot::Session).unwrap();
        let empty_sessions = empty_filtered
            .tabs
            .iter()
            .find(|g| g.tab == MentionTab::Sessions)
            .expect("sessions tab stays open on empty search");
        assert_eq!(empty_sessions.badge, "0");
        assert_eq!(empty_sessions.rows[0].id, "empty:no-match");

        // Files tab paginates 11 hits into 10 visible + has_next ("1–10+").
        s.mention_tab = MentionTab::Files;
        let files_data = mention_popup_groups(&s, Slot::Session).unwrap();
        let files_group = files_data
            .tabs
            .iter()
            .find(|g| g.tab == MentionTab::Files)
            .unwrap();
        assert_eq!(files_group.rows.len(), 10);
        assert_eq!(files_group.badge, "10+");
        let files_page = files_group.page_info.as_ref().expect("files pagination");
        assert_eq!(files_page.page, 0);
        assert!(!files_page.has_prev);
        assert!(files_page.has_next);
        assert_eq!(files_page.summary, "1–10+");
    }

    #[test]
    fn mention_panel_keeps_fixed_height_text_only_highlight_and_survives_arrow_left() {
        use muqun_gateway::agents::AgentSessionInfo;
        use rune::runtime::{Env, Runtime};

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.splash = None;
        s.agents = vec![
            test_agent("claude", true, true, true, true),
            test_agent("codex", true, true, true, true),
        ];
        s.peers = vec![test_peer("srv-mini", "mini", true, false, false)];

        let mut sessions: Vec<AgentSessionInfo> = Vec::new();
        sessions.push(
            serde_json::from_value(serde_json::json!({
                "asid": "ses-current",
                "agent_id": "claude",
                "title": "Current work",
                "directory": "/work/repo",
                "status": "idle",
                "updated_ms": 1000
            }))
            .unwrap(),
        );
        for idx in 1..=15 {
            sessions.push(
                serde_json::from_value(serde_json::json!({
                    "asid": format!("ses-{idx:02}"),
                    "agent_id": "codex",
                    "title": format!("Feature task {idx:02}"),
                    "directory": "/work/repo",
                    "status": "idle",
                    "updated_ms": 900 - idx
                }))
                .unwrap(),
            );
        }
        s.sessions = sessions;
        s.selected = Some("ses-current".into());
        s.mode = crate::ui::Mode::Session;
        s.draft = fresh("@");
        s.draft.set_caret(1);
        s.draft.focused = true;

        let mut rt = Runtime::new(s, crate::ui::view, (1280.0, 820.0), Env::new(true, 1.0));
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }

        // Fixed height across Agents (1 item, no search/pagination), Sessions (10 items + search + pagination),
        // Computers (1 item), and Files (empty notice + search).
        let mut heights = Vec::new();
        for tab in [
            MentionTab::Agents,
            MentionTab::Sessions,
            MentionTab::Computers,
            MentionTab::Files,
        ] {
            rt.state.mention_tab = tab;
            rt.invalidate();
            rt.frame(1.0 / 60.0);
            let nodes = rt.elements();
            let panel = nodes
                .iter()
                .find(|n| n.key.as_deref() == Some("mention-popup-panel"))
                .expect("mention panel open");
            assert!(
                !nodes.iter().any(|n| n.key.as_deref() == Some("accent-bar")),
                "active mention row must use text-only highlight without left accent bar"
            );
            heights.push(panel.rect[3]);
        }
        for h in &heights[1..] {
            assert!(
                (heights[0] - h).abs() < 0.5,
                "mention panel height must stay fixed across tabs, got {heights:?}"
            );
        }

        // Pressing Left Arrow moves caret before `@` (`caret == 0`) and closes the popup cleanly without crashing.
        rt.key(rune::Key::Left.into());
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.draft.range(), (0, 0));
        assert!(
            current_popup(&rt.state, Slot::Session).is_none(),
            "popup state must immediately close when caret moves before `@`"
        );
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            !rt.elements()
                .iter()
                .any(|n| n.key.as_deref() == Some("mention-popup-panel")),
            "moving caret before `@` must cleanly close mention panel"
        );

        // Pressing Right Arrow moves caret back after `@` (`caret == 1`) and reopens the popup cleanly.
        rt.key(rune::Key::Right.into());
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.draft.range(), (1, 1));
        assert!(
            current_popup(&rt.state, Slot::Session).is_some()
                && rt
                    .elements()
                    .iter()
                    .any(|n| n.key.as_deref() == Some("mention-popup-panel")),
            "moving caret back after `@` must reopen mention panel"
        );
    }

    #[test]
    fn extract_bot_messages_handles_multiple_bots_dedups_and_strips_cleanly() {
        use crate::ui::orchestration::bots::{Listing, MaoBot, MaoBotSpec};

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.orchestration.bots.by_computer.insert(
            "local".into(),
            Listing::Listed(vec![
                MaoBot {
                    id: "b_ada".into(),
                    name: "Ada".into(),
                    spec: MaoBotSpec {
                        agent: "pi".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                MaoBot {
                    id: "b_rex".into(),
                    name: "Rex".into(),
                    spec: MaoBotSpec {
                        agent: "codex".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                MaoBot {
                    id: "b_doc".into(),
                    name: "Doc".into(),
                    spec: MaoBotSpec {
                        agent: "claude".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ]),
        );
        s.selected = Some("ses-current".into());
        s.draft = fresh("");
        s.draft.insert_pill("bot:b_ada", "@Ada");
        s.draft.insert(" please inspect logic with @Rex and @Ada");

        let (bots, cleaned) =
            extract_bot_messages(&s, Slot::Session).expect("should extract multiple bots");
        let ids: Vec<&str> = bots.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, vec!["b_ada", "b_rex"]);
        assert_eq!(cleaned, "please inspect logic with and");
    }
}

/// Deliver completed uploads only when their original composer is visible again.
pub(super) fn restore_attachments(s: &mut UiState) {
    let (slot, comp, target) = match s.mode {
        super::Mode::Home => (Slot::Start, s.current_computer().to_owned(), None),
        super::Mode::Session => (
            Slot::Session,
            s.active_session_computer(),
            s.selected.clone(),
        ),
        _ => return,
    };
    if let Some(files) = s.deferred_attachments.remove(&(comp, target)) {
        let valid: Vec<_> = files
            .into_iter()
            .filter(|file| {
                file.draft_token
                    .is_none_or(|id| has_image_pill(draft_of(s, slot), id))
            })
            .collect();
        staged_of_mut(s, slot).extend(valid);
        sync_composer_images(s, slot, None);
    }
}

fn has_image_pill(draft: &TextEdit, id: u64) -> bool {
    draft.pills().any(|(_, pill)| pill == format!("image:{id}"))
}

fn remove_image_pill(draft: &mut TextEdit, id: u64) {
    let ranges: Vec<_> = draft
        .pills()
        .filter(|(_, pill)| *pill == format!("image:{id}"))
        .map(|(range, _)| range)
        .collect();
    for range in ranges.into_iter().rev() {
        draft.set_selection(range.start, range.end);
        draft.insert("");
    }
}

pub(super) fn finish_staging(
    s: &mut UiState,
    id: u64,
    result: Result<crate::model::compose::StagedFile, String>,
) {
    let target = s.pending_file_targets.remove(&id);
    let linked = s.pending_image_uploads.remove(&id)
        || has_image_pill(&s.draft, id)
        || has_image_pill(&s.start_draft, id)
        || s.tiles.iter().any(|t| has_image_pill(&t.slot.draft, id));
    let mut file = match result {
        Ok(file) => file,
        Err(err) => {
            s.pending_staged_send = None;
            s.pending_image_previews.remove(&id);
            if linked {
                remove_image_pill(&mut s.draft, id);
                remove_image_pill(&mut s.start_draft, id);
                for tile in &mut s.tiles {
                    remove_image_pill(&mut tile.slot.draft, id);
                }
                let slot = if s.mode == super::Mode::Home {
                    Slot::Start
                } else {
                    Slot::Session
                };
                sync_composer_images(s, slot, None);
            }
            s.toast_error("Attachment failed", Some(err));
            return;
        }
    };
    if let Some((computer, slot)) = &target {
        match slot {
            None => {
                if computer != s.current_computer() || s.mode != super::Mode::Home {
                    file.draft_token = linked.then_some(id);
                    s.deferred_attachments
                        .entry((computer.clone(), None))
                        .or_default()
                        .push(file);
                    return;
                }
            }
            Some(asid) => {
                let is_focused_here = s.mode == super::Mode::Session
                    && s.selected.as_deref() == Some(asid.as_str())
                    && s.active_session_computer() == *computer;
                if !is_focused_here {
                    if let Some(tile_idx) = s.tile_of_on(computer, asid) {
                        if !linked {
                            s.tiles[tile_idx].slot.staged.push(file);
                            return;
                        }
                        file.draft_token = Some(id);
                        if has_image_pill(&s.tiles[tile_idx].slot.draft, id) {
                            s.tiles[tile_idx].slot.staged.push(file);
                        }
                        return;
                    }
                    if computer != s.current_computer()
                        || (s.selected.as_deref() == Some(asid.as_str())
                            && s.active_session_computer() == *computer)
                    {
                        file.draft_token = linked.then_some(id);
                        s.deferred_attachments
                            .entry((computer.clone(), Some(asid.clone())))
                            .or_default()
                            .push(file);
                        return;
                    }
                }
            }
        }
    }
    let target = target.map(|(_, slot)| slot);
    if !linked {
        match target {
            Some(Some(asid))
                if s.mode != super::Mode::Session || s.selected.as_deref() != Some(&asid) =>
            {
                if s.selected.as_deref() == Some(&asid) {
                    s.deferred_attachments
                        .entry((s.current_computer().to_owned(), Some(asid)))
                        .or_default()
                        .push(file);
                } else if let Some(tile) = s
                    .tiles
                    .iter_mut()
                    .find(|tile| tile.asid.as_deref() == Some(&asid))
                {
                    tile.slot.staged.push(file);
                } else {
                    s.toast_error(
                        "Attachment failed",
                        Some("The destination session was closed.".into()),
                    );
                }
            }
            Some(None) if s.mode != super::Mode::Home => {
                s.deferred_attachments
                    .entry((s.current_computer().to_owned(), None))
                    .or_default()
                    .push(file);
            }
            Some(None) => s.start_staged.push(file),
            None if s.mode == super::Mode::Home => s.start_staged.push(file),
            _ => s.staged.push(file),
        }
        flush_pending_staged_send(s);
        return;
    }
    file.draft_token = Some(id);
    if has_image_pill(&s.draft, id) {
        s.staged.push(file);
        sync_composer_images(s, Slot::Session, None);
    } else if has_image_pill(&s.start_draft, id) {
        s.start_staged.push(file);
        sync_composer_images(s, Slot::Start, None);
    } else if let Some(tile) = s
        .tiles
        .iter_mut()
        .find(|tile| has_image_pill(&tile.slot.draft, id))
    {
        tile.slot.staged.push(file);
        let unpilled = tile
            .slot
            .staged
            .iter()
            .filter(|f| f.image && f.draft_token.is_none())
            .count();
        renumber_image_pills(&mut tile.slot.draft, unpilled, None);
        sync_staged_image_order(&tile.slot.draft, &mut tile.slot.staged);
    } else {
        s.pending_image_previews.remove(&id);
    }
    // A removed pill cancels staging even if the upload finishes later.
    flush_pending_staged_send(s);
}

fn flush_pending_staged_send(s: &mut UiState) {
    let Some((slot, ref comp, ref target, queue)) = s.pending_staged_send else {
        return;
    };
    let matches_active = match slot {
        Slot::Session => {
            s.mode == super::Mode::Session
                && s.active_session_computer() == *comp
                && s.selected == *target
        }
        Slot::Start => {
            s.mode == super::Mode::Home && s.current_computer() == comp && target.is_none()
        }
    };
    if !matches_active {
        s.pending_staged_send = None;
        return;
    }
    if ready_to_send(s, slot) {
        s.pending_staged_send = None;
        match slot {
            Slot::Session => send_session(s, queue),
            Slot::Start => super::home::submit_start(s),
        }
    }
}

#[cfg(test)]
#[path = "composer_attachment_tests.rs"]
mod attachment_tests;
