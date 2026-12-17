//! Named Bots: profiles (a name, a role, a model, fallback models) stored in
//! a computer's gateway. The Desktop lists them per computer and edits this
//! computer's own; the gateway decides everything else.

use super::*;
use crate::hub::{CallMethod, OrchestrationError, OrchestrationRequest};

/// A Bot's model, as the gateway's `ReviewerSpec` carries it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MaoBotSpec {
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct MaoBot {
    pub id: String,
    pub name: String,
    pub role: String,
    pub spec: MaoBotSpec,
    pub fallback: Vec<MaoBotSpec>,
    pub rev: u64,
    pub updated_ms: u64,
}

/// What a run or a piece of work records about the Bot doing it.
#[allow(dead_code)] // read by the run views (wiring track)
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct MaoBotRef {
    pub id: String,
    pub name: String,
}

/// What is known of one computer's Bots.
#[derive(Debug, Default)]
pub enum Listing {
    #[default]
    Unknown,
    Reading,
    /// The read failed, or the gateway has no Bots: nothing is drawn until
    /// the next feed (re)connect reads again.
    Unavailable,
    Listed(Vec<MaoBot>),
}

#[derive(Debug)]
pub enum BotTicket {
    Read,
    Create,
    Update { id: String },
    Delete { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftError {
    NameTaken,
    Stale,
    /// The Bot being edited was deleted on another device: saving creates
    /// it anew.
    Gone,
    Refused(String),
}

/// A Bot being created (`id: None`) or edited in Settings.
#[derive(Debug)]
pub struct Draft {
    pub id: Option<String>,
    pub base_rev: Option<u64>,
    pub name: TextEdit,
    pub role: TextEdit,
    pub spec: Option<MaoBotSpec>,
    pub fallback: Vec<MaoBotSpec>,
    pub error: Option<DraftError>,
    pub saving: bool,
    /// The save request in flight: only its answer settles this draft.
    pub ticket: Option<u64>,
}

#[derive(Debug, Default)]
pub struct Bots {
    /// Keyed by the normalized computer id.
    pub by_computer: HashMap<String, Listing>,
    /// Requests in flight, with the computer each went to.
    pub tickets: HashMap<u64, (String, BotTicket)>,
    /// Settings edits the shown computer's Bots.
    pub draft: Option<Draft>,
    /// Where a keystroke lands when the draft closed before it arrived.
    pub spare: TextEdit,
    /// When a saved Bot was taken from a write answer, by (computer, id), on
    /// the ticket clock: a read sent before that knows less than the list.
    pub applied: HashMap<(String, String), u64>,
    /// Bots deleted from here, by (computer, id): ids are never reused, so an
    /// older read never brings one back.
    pub deleted: HashSet<(String, String)>,
}

pub(super) const MAX_NAME_CHARS: usize = 40;
pub(super) const MAX_ROLE_CHARS: usize = 2000;
pub(super) const MAX_FALLBACK: usize = 4;
const MAX_REFUSAL_CHARS: usize = 160;

/// Text from a gateway or a refusal, safe to draw on one line: control and
/// invisible formatting characters dropped, whitespace runs folded to one
/// space, at most `max` characters.
pub(super) fn clean_line(text: &str, max: usize) -> String {
    let words: Vec<String> = text
        .split(char::is_whitespace)
        .map(|w| {
            w.chars()
                .filter(|&c| !c.is_control() && !is_invisible(c))
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .collect();
    let line = words.join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut out: String = line.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Zero-width, direction and other formatting characters.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}')
}

/// The name as sent: no control characters, trimmed.
fn sent_name(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// The role as sent: line breaks as `\n`, no other control characters but
/// tabs, trimmed.
fn sent_role(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect::<String>()
        .trim()
        .to_string()
}

fn send_call(
    s: &mut UiState,
    computer: &str,
    kind: BotTicket,
    method: CallMethod,
    path: String,
    body: Option<serde_json::Value>,
) -> u64 {
    let ticket = s.next_token;
    s.next_token += 1;
    s.orchestration
        .bots
        .tickets
        .insert(ticket, (computer.to_string(), kind));
    s.send(Command::Orchestration {
        computer: computer.to_string(),
        ticket,
        request: OrchestrationRequest::Call { method, path, body },
    });
    ticket
}

/// `computer`'s feed (re)connected or resynced: read its Bots, unless a read
/// is already on its way. A list already held stays shown meanwhile.
pub(super) fn on_feed(s: &mut UiState, computer: &str) {
    let key = crate::config::normalize_active_computer(computer);
    let reading = s
        .orchestration
        .bots
        .tickets
        .values()
        .any(|(c, kind)| *c == key && matches!(kind, BotTicket::Read));
    if reading {
        return;
    }
    let listing = s
        .orchestration
        .bots
        .by_computer
        .entry(key.clone())
        .or_default();
    if !matches!(listing, Listing::Listed(_)) {
        *listing = Listing::Reading;
    }
    send_call(
        s,
        &key,
        BotTicket::Read,
        CallMethod::Get,
        "bots".into(),
        None,
    );
}

/// The shown computer's Bots, read once when nothing is known of them yet
/// (at app start and on a switch). Fire-and-forget.
pub(crate) fn ensure_shown_read(s: &mut UiState) {
    let shown = shown_computer(s);
    if matches!(
        s.orchestration.bots.by_computer.get(&shown),
        None | Some(Listing::Unknown)
    ) {
        on_feed(s, &shown);
    }
}

/// Another computer is shown: an edit open on the one left is dropped, and
/// the shown one's Bots are read when nothing is known of them.
pub(super) fn on_computer_shown(s: &mut UiState) {
    close_draft(s);
    ensure_shown_read(s);
}

/// This computer's Bots, or none while they are not known.
pub(crate) fn listed<'a>(s: &'a UiState, computer: &str) -> &'a [MaoBot] {
    match s
        .orchestration
        .bots
        .by_computer
        .get(&crate::config::normalize_active_computer(computer))
    {
        Some(Listing::Listed(bots)) => bots,
        _ => &[],
    }
}

/// A Bot off the wire, kept only when its id can sit in a request path.
fn parse_bot(value: &serde_json::Value) -> Option<MaoBot> {
    let bot: MaoBot = serde_json::from_value(value.clone()).ok()?;
    let plain = !bot.id.is_empty()
        && bot.id != "."
        && bot.id != ".."
        && !bot.id.contains(['/', '?', '#', '\\'])
        && !bot.id.chars().any(char::is_control);
    plain.then_some(bot)
}

/// Take `bot`, from a write answer, into `computer`'s list unless a newer
/// one is held, and remember when.
fn upsert(s: &mut UiState, computer: &str, bot: MaoBot) {
    let stamp = s.next_token;
    let bots = &mut s.orchestration.bots;
    let Some(Listing::Listed(list)) = bots.by_computer.get_mut(computer) else {
        return;
    };
    let id = bot.id.clone();
    match list.iter_mut().find(|b| b.id == bot.id) {
        Some(held) if held.rev <= bot.rev => *held = bot,
        Some(_) => {}
        None => list.push(bot),
    }
    bots.applied.insert((computer.to_string(), id), stamp);
}

/// A read answer merged into what is held: a Bot held at a newer `rev`
/// stays, one written here since the read went out stays, one deleted here
/// never comes back.
fn take_read(s: &mut UiState, computer: &str, ticket: u64, fresh: Vec<MaoBot>) {
    let bots = &mut s.orchestration.bots;
    let held = match bots.by_computer.remove(computer) {
        Some(Listing::Listed(held)) => held,
        _ => Vec::new(),
    };
    let key = |id: &str| (computer.to_string(), id.to_string());
    let mut list: Vec<MaoBot> = fresh
        .into_iter()
        .filter(|b| !bots.deleted.contains(&key(&b.id)))
        .map(|b| match held.iter().find(|h| h.id == b.id) {
            Some(h) if h.rev > b.rev => h.clone(),
            _ => b,
        })
        .collect();
    for h in held {
        let newer = bots.applied.get(&key(&h.id)).is_some_and(|&at| at > ticket);
        if newer && !list.iter().any(|b| b.id == h.id) {
            list.push(h);
        }
    }
    bots.by_computer
        .insert(computer.to_string(), Listing::Listed(list));
    if computer == shown_computer(s) {
        orphan_draft(s);
    }
}

/// An edit of a Bot no longer listed (deleted on another device) stays open
/// as a new Bot, with the person's text.
fn orphan_draft(s: &mut UiState) {
    let gone = match s.orchestration.bots.draft.as_ref() {
        Some(Draft { id: Some(id), .. }) => !is_listed(s, &shown_computer(s), id),
        _ => false,
    };
    if let Some(draft) = s.orchestration.bots.draft.as_mut().filter(|_| gone) {
        draft.id = None;
        draft.base_rev = None;
        draft.saving = false;
        draft.ticket = None;
        draft.error = Some(DraftError::Gone);
    }
}

fn is_listed(s: &UiState, computer: &str, id: &str) -> bool {
    listed(s, computer).iter().any(|b| b.id == id)
}

/// A refusal as the person reads it: the reason cleaned and capped, never
/// an echo of the role; "Could not save" when the outcome is unknown.
fn refusal(s: &UiState, message: Option<&str>, uncertain: bool) -> DraftError {
    let generic = || tr(s.cfg.general.language, "Could not save");
    let role = s
        .orchestration
        .bots
        .draft
        .as_ref()
        .map(|d| clean_line(&d.role.text, usize::MAX))
        .unwrap_or_default();
    let reason = match message.map(|m| clean_line(m, MAX_REFUSAL_CHARS)) {
        _ if uncertain => generic(),
        Some(m) if !m.is_empty() && (role.chars().count() < 8 || !m.contains(&role)) => m,
        _ => generic(),
    };
    DraftError::Refused(reason)
}

/// What a `409` body means for a draft: the name is taken, the stored Bot
/// (a stale `base_rev`), or another refusal.
fn conflict(s: &UiState, body: &serde_json::Value) -> (DraftError, Option<MaoBot>) {
    let code = body.pointer("/error/code").and_then(|v| v.as_str());
    match code {
        Some("name_taken") => (DraftError::NameTaken, None),
        Some(code) => {
            let message = body
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or(code);
            (refusal(s, Some(message), false), None)
        }
        None => match parse_bot(body) {
            Some(stored) => (DraftError::Stale, Some(stored)),
            None => (refusal(s, None, false), None),
        },
    }
}

fn close_draft(s: &mut UiState) {
    s.orchestration.bots.draft = None;
    s.orchestration.bots.spare = TextEdit::default();
}

/// A create or update answer: the saved Bot closes the draft; a refusal
/// keeps it with the reason; a stale edit shows the stored Bot and keeps the
/// person's text on its revision. Only the draft that sent `ticket` is
/// touched.
fn on_saved(
    s: &mut UiState,
    computer: &str,
    ticket: u64,
    id: Option<&str>,
    result: &Result<serde_json::Value, OrchestrationError>,
) {
    let (error, stored) = match result {
        Ok(answer) => match answer.get("conflict") {
            Some(body) => conflict(s, body),
            None => {
                if let Some(bot) = parse_bot(answer) {
                    if id.is_none_or(|id| is_listed(s, computer, id)) {
                        upsert(s, computer, bot);
                    }
                }
                let mine = s.orchestration.bots.draft.as_ref().and_then(|d| d.ticket);
                if mine == Some(ticket) {
                    close_draft(s);
                }
                return;
            }
        },
        Err(err) => (refusal(s, Some(&err.message), err.uncertain), None),
    };
    let stored_rev = stored.as_ref().map(|b| b.rev);
    if let Some(stored) = stored {
        if id.is_some_and(|id| is_listed(s, computer, id)) {
            upsert(s, computer, stored);
        }
    }
    let draft = s.orchestration.bots.draft.as_mut();
    if let Some(draft) = draft.filter(|d| d.ticket == Some(ticket)) {
        draft.saving = false;
        draft.ticket = None;
        draft.error = Some(error);
        if stored_rev.is_some() {
            draft.base_rev = stored_rev;
        }
    }
}

fn on_deleted(
    s: &mut UiState,
    computer: &str,
    id: &str,
    result: &Result<serde_json::Value, OrchestrationError>,
) {
    if !is_listed(s, computer, id) {
        return;
    }
    let language = s.cfg.general.language;
    match result {
        Ok(answer) => match answer.get("conflict") {
            Some(body) => {
                if let (DraftError::Stale, Some(stored)) = conflict(s, body) {
                    upsert(s, computer, stored);
                }
                s.notify(
                    ToastLevel::Warning,
                    tr(language, "Changed on another device; showing the latest"),
                    None,
                );
            }
            None => {
                let bots = &mut s.orchestration.bots;
                if let Some(Listing::Listed(list)) = bots.by_computer.get_mut(computer) {
                    list.retain(|b| b.id != id);
                }
                bots.deleted.insert((computer.to_string(), id.to_string()));
                let editing = bots
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.id.as_deref() == Some(id));
                if editing {
                    close_draft(s);
                }
            }
        },
        Err(err) => {
            let reason = if err.uncertain {
                None
            } else {
                Some(clean_line(&err.message, MAX_REFUSAL_CHARS))
            };
            s.notify(ToastLevel::Error, tr(language, "Could not delete"), reason);
        }
    }
}

/// The answer to a request sent with `ticket`; false when it was not a Bot
/// request.
pub(super) fn on_answer(
    s: &mut UiState,
    ticket: u64,
    result: &Result<serde_json::Value, OrchestrationError>,
) -> bool {
    let Some((computer, kind)) = s.orchestration.bots.tickets.remove(&ticket) else {
        return false;
    };
    match kind {
        BotTicket::Read => {
            let bots = result.as_ref().ok().and_then(|answer| {
                answer
                    .get("bots")?
                    .as_array()
                    .map(|bots| bots.iter().filter_map(parse_bot).collect())
            });
            match bots {
                Some(bots) => take_read(s, &computer, ticket, bots),
                // A list already held outlives a failed re-read.
                None => {
                    let listing = s
                        .orchestration
                        .bots
                        .by_computer
                        .entry(computer)
                        .or_default();
                    if !matches!(listing, Listing::Listed(_)) {
                        *listing = Listing::Unavailable;
                    }
                }
            }
        }
        BotTicket::Create => on_saved(s, &computer, ticket, None, result),
        BotTicket::Update { id } => on_saved(s, &computer, ticket, Some(&id), result),
        BotTicket::Delete { id } => on_deleted(s, &computer, &id, result),
    }
    true
}

fn open_draft(s: &mut UiState, draft: Draft) {
    s.orchestration.bots.draft = Some(draft);
    s.orchestration.bots.spare = TextEdit::default();
}

/// Open the editor for a new Bot.
pub(super) fn begin_new(s: &mut UiState) {
    open_draft(
        s,
        Draft {
            id: None,
            base_rev: None,
            name: TextEdit::new(""),
            role: TextEdit::new(""),
            spec: None,
            fallback: Vec::new(),
            error: None,
            saving: false,
            ticket: None,
        },
    );
}

/// Open the editor on the shown computer's Bot `id`.
pub(super) fn begin_edit(s: &mut UiState, id: &str) {
    let Some(bot) = listed(s, &shown_computer(s)).iter().find(|b| b.id == id) else {
        return;
    };
    let draft = Draft {
        id: Some(bot.id.clone()),
        base_rev: Some(bot.rev),
        name: TextEdit::new(&bot.name),
        role: TextEdit::new(&bot.role),
        spec: Some(bot.spec.clone()),
        fallback: bot.fallback.clone(),
        error: None,
        saving: false,
        ticket: None,
    };
    open_draft(s, draft);
}

/// Whether the draft can be sent: a name and a model within the limits, and
/// nothing in flight.
pub(super) fn can_save(draft: &Draft) -> bool {
    let name = sent_name(&draft.name.text);
    !draft.saving
        && !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && sent_role(&draft.role.text).chars().count() <= MAX_ROLE_CHARS
        && draft.spec.is_some()
}

/// Send the draft: a new Bot, or the edit on the revision it was based on.
pub(super) fn save(s: &mut UiState) {
    let Some(draft) = s.orchestration.bots.draft.as_ref() else {
        return;
    };
    if !can_save(draft) {
        return;
    }
    let mut body = serde_json::json!({
        "name": sent_name(&draft.name.text),
        "role": sent_role(&draft.role.text),
        "spec": draft.spec,
        "fallback": draft.fallback,
    });
    let (kind, method, path) = match (draft.id.clone(), draft.base_rev) {
        (Some(id), base_rev) => {
            body["base_rev"] = serde_json::json!(base_rev);
            let path = format!("bots/{id}");
            (BotTicket::Update { id }, CallMethod::Put, path)
        }
        (None, _) => (BotTicket::Create, CallMethod::Post, "bots".to_string()),
    };
    let shown = shown_computer(s);
    let ticket = send_call(s, &shown, kind, method, path, Some(body));
    if let Some(draft) = s.orchestration.bots.draft.as_mut() {
        draft.saving = true;
        draft.ticket = Some(ticket);
        draft.error = None;
    }
}

/// Delete the shown computer's Bot `id`, on the revision shown.
pub(super) fn delete(s: &mut UiState, id: &str) {
    let shown = shown_computer(s);
    let Some(rev) = listed(s, &shown).iter().find(|b| b.id == id).map(|b| b.rev) else {
        return;
    };
    let deleting = s
        .orchestration
        .bots
        .tickets
        .values()
        .any(|(_, kind)| matches!(kind, BotTicket::Delete { id: d } if d == id));
    if deleting {
        return;
    }
    send_call(
        s,
        &shown,
        BotTicket::Delete { id: id.to_string() },
        CallMethod::Post,
        format!("bots/{id}/delete"),
        Some(serde_json::json!({ "base_rev": rev })),
    );
}

/// Close the editor without saving.
pub(super) fn cancel(s: &mut UiState) {
    close_draft(s);
    if matches!(&s.menu, Some(OpenMenu::Setting(key)) if key.starts_with("bot-")) {
        s.menu = None;
    }
}

/// A Bot's model as a pool entry, for the model picker and its labels.
pub(super) fn spec_role(spec: &MaoBotSpec) -> Option<MaoRoleConfig> {
    let value = serde_json::to_value(spec).ok()?;
    parse_role_slice_json(std::slice::from_ref(&value)).pop()
}

/// A pool entry (what the model picker gives) as a Bot's model.
pub(super) fn role_spec(role: &MaoRoleConfig) -> Option<MaoBotSpec> {
    let value = build_role_slice_json(std::slice::from_ref(role)).pop()?;
    serde_json::from_value(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::commands::CommandReceiver;
    use serde_json::json;

    type Sent = (String, u64, OrchestrationRequest);

    fn state() -> (UiState, CommandReceiver) {
        let (tx, rx) = crate::model::commands::channel();
        (UiState::new(tx), rx)
    }

    fn show_computer(s: &mut UiState, computer: &str) {
        s.cfg.current_computer = computer.into();
    }

    fn sent(rx: &mut CommandReceiver) -> Vec<Sent> {
        let mut out = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                computer,
                ticket,
                request,
            } = cmd
            {
                out.push((computer, ticket, request));
            }
        }
        out
    }

    fn answer(s: &mut UiState, ticket: u64, result: Result<serde_json::Value, OrchestrationError>) {
        assert!(on_answer(s, ticket, &result));
    }

    fn spec(agent: &str, model: &str) -> MaoBotSpec {
        MaoBotSpec {
            agent: agent.into(),
            model: Some(model.into()),
            ..Default::default()
        }
    }

    fn type_into(s: &mut UiState, name: &str, role: &str) {
        let draft = s.orchestration.bots.draft.as_mut().unwrap();
        draft.name = TextEdit::new(name);
        draft.role = TextEdit::new(role);
    }

    /// Read this computer's list and answer it with `bots`.
    fn list_local(s: &mut UiState, rx: &mut CommandReceiver, bots: serde_json::Value) {
        on_feed(s, "local");
        let [(_, ticket, _)]: [Sent; 1] = sent(rx).try_into().unwrap();
        answer(s, ticket, Ok(json!({ "bots": bots })));
    }

    fn ada(rev: u64, role: &str) -> serde_json::Value {
        json!({"id":"b_1","name":"Ada","role":role,"spec":{"agent":"claude","model":"opus"},
               "fallback":[],"rev":rev,"updated_ms":rev})
    }

    #[test]
    fn saving_a_new_bot_goes_to_the_shown_computers_gateway_and_lists_the_answer() {
        let (mut s, mut rx) = state();
        show_computer(&mut s, "studio");
        on_feed(&mut s, "studio");
        let [(_, ticket, _)]: [Sent; 1] = sent(&mut rx).try_into().unwrap();
        answer(&mut s, ticket, Ok(json!({ "bots": [] })));
        begin_new(&mut s);
        type_into(&mut s, "Ada", "Reviews Rust.");
        s.orchestration.bots.draft.as_mut().unwrap().spec = Some(spec("claude", "opus"));
        save(&mut s);
        let [(
            computer,
            ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Post,
                path,
                body,
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected one create")
        };
        assert_eq!((computer.as_str(), path.as_str()), ("studio", "bots"));
        assert_eq!(
            body.unwrap(),
            json!({"name":"Ada","role":"Reviews Rust.","spec":{"agent":"claude","model":"opus"},"fallback":[]})
        );
        answer(&mut s, ticket, Ok(ada(1, "Reviews Rust.")));
        assert_eq!(
            listed(&s, "studio")
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>(),
            ["Ada"]
        );
        assert!(listed(&s, "local").is_empty());
        assert!(s.orchestration.bots.draft.is_none());
    }

    #[test]
    fn a_name_taken_answer_keeps_the_draft_with_the_error() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, "")]));
        begin_new(&mut s);
        type_into(&mut s, "ADA", "Writes docs.");
        s.orchestration.bots.draft.as_mut().unwrap().spec = Some(spec("codex", "gpt"));
        save(&mut s);
        let [(_, ticket, _)]: [Sent; 1] = sent(&mut rx).try_into().unwrap();
        answer(
            &mut s,
            ticket,
            Ok(
                json!({"conflict":{"error":{"code":"name_taken","message":"taken"},"bot":ada(1, "")}}),
            ),
        );
        let d = s.orchestration.bots.draft.as_ref().unwrap();
        assert_eq!(
            (d.name.text.as_str(), d.error.clone(), d.saving),
            ("ADA", Some(DraftError::NameTaken), false)
        );
        assert_eq!(listed(&s, "local").len(), 1);
    }

    #[test]
    fn a_stale_edit_shows_the_stored_bot_and_keeps_the_draft() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, "Reviews Rust.")]));
        begin_edit(&mut s, "b_1");
        s.orchestration.bots.draft.as_mut().unwrap().role = TextEdit::new("Reviews Go.");
        save(&mut s);
        let [(
            _,
            ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Put,
                path,
                body,
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected one update")
        };
        assert_eq!(path, "bots/b_1");
        assert_eq!(body.unwrap()["base_rev"], json!(1));
        answer(
            &mut s,
            ticket,
            Ok(json!({ "conflict": ada(2, "Reviews C.") })),
        );
        assert_eq!(listed(&s, "local")[0].role, "Reviews C.");
        let d = s.orchestration.bots.draft.as_ref().unwrap();
        assert_eq!(
            (d.role.text.as_str(), d.base_rev, d.error.clone()),
            ("Reviews Go.", Some(2), Some(DraftError::Stale))
        );
        save(&mut s);
        let [(
            _,
            _,
            OrchestrationRequest::Call {
                method: CallMethod::Put,
                path,
                body,
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected one more update")
        };
        assert_eq!(path, "bots/b_1");
        assert_eq!(body.unwrap()["base_rev"], json!(2));
    }

    #[test]
    fn a_gateway_without_bots_shows_none_and_a_reconnect_reads_again() {
        let (mut s, mut rx) = state();
        on_feed(&mut s, "local");
        on_feed(&mut s, "local");
        let [(
            _,
            ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Get,
                path,
                ..
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected one read")
        };
        assert_eq!(path, "bots");
        answer(
            &mut s,
            ticket,
            Err(OrchestrationError {
                message: "Orchestration not found".into(),
                uncertain: false,
                unsupported: false,
            }),
        );
        assert!(matches!(
            s.orchestration.bots.by_computer["local"],
            Listing::Unavailable
        ));
        assert!(listed(&s, "local").is_empty());
        on_feed(&mut s, "local");
        assert!(matches!(
            sent(&mut rx).as_slice(),
            [(
                _,
                _,
                OrchestrationRequest::Call {
                    method: CallMethod::Get,
                    ..
                }
            )]
        ));
    }

    fn ids(s: &UiState, computer: &str) -> Vec<String> {
        listed(s, computer).iter().map(|b| b.id.clone()).collect()
    }

    fn bot(id: &str, name: &str, rev: u64) -> serde_json::Value {
        json!({"id":id,"name":name,"role":"","spec":{"agent":"claude"},"fallback":[],"rev":rev})
    }

    fn one_call(rx: &mut CommandReceiver) -> (u64, CallMethod, String, Option<serde_json::Value>) {
        let [(_, ticket, OrchestrationRequest::Call { method, path, body })]: [Sent; 1] =
            sent(rx).try_into().unwrap()
        else {
            panic!("expected one call")
        };
        (ticket, method, path, body)
    }

    #[test]
    fn deleting_sends_the_shown_rev_once_and_removes_the_bot() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(3, "")]));
        delete(&mut s, "b_1");
        delete(&mut s, "b_1");
        let (ticket, method, path, body) = one_call(&mut rx);
        assert_eq!(
            (method, path.as_str()),
            (CallMethod::Post, "bots/b_1/delete")
        );
        assert_eq!(body.unwrap(), json!({"base_rev": 3}));
        answer(&mut s, ticket, Ok(json!({"deleted": "b_1", "rev": 4})));
        assert!(listed(&s, "local").is_empty());
    }

    #[test]
    fn an_answer_after_switching_computers_lands_where_it_was_sent() {
        let (mut s, mut rx) = state();
        show_computer(&mut s, "studio");
        on_feed(&mut s, "studio");
        let (ticket, ..) = one_call(&mut rx);
        show_computer(&mut s, "local");
        answer(&mut s, ticket, Ok(json!({ "bots": [ada(1, "")] })));
        assert_eq!(ids(&s, "studio"), ["b_1"]);
        assert!(listed(&s, "local").is_empty());
    }

    #[test]
    fn a_listed_bot_with_a_path_like_id_offers_nothing_to_act_on() {
        let (mut s, mut rx) = state();
        list_local(
            &mut s,
            &mut rx,
            json!([bot("../x", "Evil", 1), bot("a/b", "Odd", 1), ada(1, "")]),
        );
        assert_eq!(ids(&s, "local"), ["b_1"]);
        delete(&mut s, "../x");
        begin_edit(&mut s, "a/b");
        assert!(sent(&mut rx).is_empty());
        assert!(s.orchestration.bots.draft.is_none());
    }

    #[test]
    fn a_failed_re_read_keeps_the_list_and_the_open_draft() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, "")]));
        begin_edit(&mut s, "b_1");
        s.orchestration.bots.draft.as_mut().unwrap().role = TextEdit::new("Mine");
        on_feed(&mut s, "local");
        let (ticket, ..) = one_call(&mut rx);
        answer(
            &mut s,
            ticket,
            Err(OrchestrationError {
                message: "Computer is still switching; wait for it to connect".into(),
                uncertain: false,
                unsupported: false,
            }),
        );
        assert_eq!(ids(&s, "local"), ["b_1"]);
        let d = s.orchestration.bots.draft.as_ref().unwrap();
        assert_eq!(
            (d.id.as_deref(), d.role.text.as_str()),
            (Some("b_1"), "Mine")
        );
    }

    #[test]
    fn an_older_read_neither_undoes_a_save_nor_restores_a_delete() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, ""), bot("b_2", "Bob", 1)]));
        on_feed(&mut s, "local");
        let (read, ..) = one_call(&mut rx);
        delete(&mut s, "b_2");
        let (deleting, ..) = one_call(&mut rx);
        answer(&mut s, deleting, Ok(json!({"deleted": "b_2", "rev": 2})));
        begin_new(&mut s);
        type_into(&mut s, "Cy", "");
        s.orchestration.bots.draft.as_mut().unwrap().spec = Some(spec("claude", "opus"));
        save(&mut s);
        let (creating, ..) = one_call(&mut rx);
        answer(&mut s, creating, Ok(bot("b_3", "Cy", 3)));
        answer(
            &mut s,
            read,
            Ok(json!({ "bots": [ada(1, ""), bot("b_2", "Bob", 1)] })),
        );
        assert_eq!(ids(&s, "local"), ["b_1", "b_3"]);
    }

    #[test]
    fn an_edit_of_a_bot_deleted_elsewhere_stays_open_as_a_new_bot() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, "")]));
        begin_edit(&mut s, "b_1");
        s.orchestration.bots.draft.as_mut().unwrap().role = TextEdit::new("Mine");
        on_feed(&mut s, "local");
        let (read, ..) = one_call(&mut rx);
        answer(&mut s, read, Ok(json!({ "bots": [] })));
        let d = s.orchestration.bots.draft.as_ref().unwrap();
        assert_eq!(
            (d.id.as_deref(), d.role.text.as_str(), d.error.clone()),
            (None, "Mine", Some(DraftError::Gone))
        );
        save(&mut s);
        let (_, method, path, _) = one_call(&mut rx);
        assert_eq!((method, path.as_str()), (CallMethod::Post, "bots"));
    }

    #[test]
    fn a_draft_goes_out_cleaned_and_an_overlong_name_stays_home() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([]));
        begin_new(&mut s);
        type_into(&mut s, &"A".repeat(41), "x");
        s.orchestration.bots.draft.as_mut().unwrap().spec = Some(spec("claude", "opus"));
        save(&mut s);
        assert!(sent(&mut rx).is_empty());
        type_into(&mut s, " Ada\u{7} ", "One.\r\nTwo.\u{1b}\tEnd");
        save(&mut s);
        let (ticket, _, _, body) = one_call(&mut rx);
        let body = body.unwrap();
        assert_eq!(
            (body["name"].as_str(), body["role"].as_str()),
            (Some("Ada"), Some("One.\nTwo.\tEnd"))
        );
        let role = "One.\nTwo.\tEnd";
        answer(
            &mut s,
            ticket,
            Err(OrchestrationError {
                message: format!("invalid_role: {role}"),
                uncertain: false,
                unsupported: false,
            }),
        );
        let d = s.orchestration.bots.draft.as_ref().unwrap();
        assert!(matches!(&d.error, Some(DraftError::Refused(reason)) if !reason.contains("Two.")));
        assert!(!d.saving);
    }
}
