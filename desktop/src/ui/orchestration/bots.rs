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
}

#[derive(Debug, Default)]
pub struct Bots {
    /// Keyed by the normalized computer id.
    pub by_computer: HashMap<String, Listing>,
    /// Requests in flight, with the computer each went to.
    pub tickets: HashMap<u64, (String, BotTicket)>,
    /// Settings edits this computer's (`SETTINGS_GATEWAY`) Bots.
    pub draft: Option<Draft>,
    /// Where a keystroke lands when the draft closed before it arrived.
    pub spare: TextEdit,
}

fn send_call(
    s: &mut UiState,
    computer: &str,
    kind: BotTicket,
    method: CallMethod,
    path: String,
    body: Option<serde_json::Value>,
) {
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
    let plain =
        !bot.id.is_empty() && bot.id != "." && bot.id != ".." && !bot.id.contains(['/', '?', '#']);
    plain.then_some(bot)
}

/// Take `bot` into `computer`'s list unless a newer one is held. Returns
/// false when the list is not held.
fn upsert(s: &mut UiState, computer: &str, bot: MaoBot) -> bool {
    let Some(Listing::Listed(bots)) = s.orchestration.bots.by_computer.get_mut(computer) else {
        return false;
    };
    match bots.iter_mut().find(|b| b.id == bot.id) {
        Some(held) if held.rev <= bot.rev => *held = bot,
        Some(_) => {}
        None => bots.push(bot),
    }
    true
}

fn is_listed(s: &UiState, computer: &str, id: &str) -> bool {
    listed(s, computer).iter().any(|b| b.id == id)
}

/// What a `409` body means for a draft: the name is taken, the stored Bot
/// (a stale `base_rev`), or another refusal.
fn conflict(body: &serde_json::Value) -> (DraftError, Option<MaoBot>) {
    let code = body.pointer("/error/code").and_then(|v| v.as_str());
    match code {
        Some("name_taken") => (DraftError::NameTaken, None),
        Some(code) => {
            let message = body
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or(code);
            (DraftError::Refused(message.to_string()), None)
        }
        None => match parse_bot(body) {
            Some(stored) => (DraftError::Stale, Some(stored)),
            None => (DraftError::Refused(body.to_string()), None),
        },
    }
}

/// The draft the answer is for: a new Bot's, or the edit of `id`.
fn draft_for<'a>(s: &'a mut UiState, id: Option<&str>) -> Option<&'a mut Draft> {
    s.orchestration
        .bots
        .draft
        .as_mut()
        .filter(|d| d.id.as_deref() == id)
}

/// A create or update answer: the saved Bot closes the draft; a refusal
/// keeps it with the reason; a stale edit shows the stored Bot and keeps the
/// person's text on its revision.
fn on_saved(
    s: &mut UiState,
    computer: &str,
    id: Option<&str>,
    result: &Result<serde_json::Value, OrchestrationError>,
) {
    let (error, stored) = match result {
        Ok(answer) => match answer.get("conflict") {
            Some(body) => conflict(body),
            None => {
                if let Some(bot) = parse_bot(answer) {
                    if id.is_none_or(|id| is_listed(s, computer, id)) {
                        upsert(s, computer, bot);
                    }
                }
                if draft_for(s, id).is_some_and(|d| d.saving) {
                    s.orchestration.bots.draft = None;
                }
                return;
            }
        },
        Err(err) => (DraftError::Refused(err.message.clone()), None),
    };
    let stored_rev = stored.as_ref().map(|b| b.rev);
    if let Some(stored) = stored {
        if id.is_some_and(|id| is_listed(s, computer, id)) {
            upsert(s, computer, stored);
        }
    }
    // A draft cancelled and opened again while the save was out is a new one.
    if let Some(draft) = draft_for(s, id).filter(|d| d.saving) {
        draft.saving = false;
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
                if let (DraftError::Stale, Some(stored)) = conflict(body) {
                    upsert(s, computer, stored);
                }
                s.notify(
                    ToastLevel::Warning,
                    tr(language, "Changed on another device; showing the latest"),
                    None,
                );
            }
            None => {
                if let Some(Listing::Listed(bots)) =
                    s.orchestration.bots.by_computer.get_mut(computer)
                {
                    bots.retain(|b| b.id != id);
                }
                if draft_for(s, Some(id)).is_some() {
                    s.orchestration.bots.draft = None;
                }
            }
        },
        Err(err) => s.notify(
            ToastLevel::Error,
            tr(language, "Could not delete"),
            Some(err.message.clone()),
        ),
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
            let listing = match bots {
                Some(bots) => Listing::Listed(bots),
                None => Listing::Unavailable,
            };
            s.orchestration.bots.by_computer.insert(computer, listing);
        }
        BotTicket::Create => on_saved(s, &computer, None, result),
        BotTicket::Update { id } => on_saved(s, &computer, Some(&id), result),
        BotTicket::Delete { id } => on_deleted(s, &computer, &id, result),
    }
    true
}

/// Open the editor for a new Bot.
pub(super) fn begin_new(s: &mut UiState) {
    s.orchestration.bots.draft = Some(Draft {
        id: None,
        base_rev: None,
        name: TextEdit::new(""),
        role: TextEdit::new(""),
        spec: None,
        fallback: Vec::new(),
        error: None,
        saving: false,
    });
}

/// Open the editor on this computer's Bot `id`.
pub(super) fn begin_edit(s: &mut UiState, id: &str) {
    let Some(bot) = listed(s, SETTINGS_GATEWAY).iter().find(|b| b.id == id) else {
        return;
    };
    s.orchestration.bots.draft = Some(Draft {
        id: Some(bot.id.clone()),
        base_rev: Some(bot.rev),
        name: TextEdit::new(&bot.name),
        role: TextEdit::new(&bot.role),
        spec: Some(bot.spec.clone()),
        fallback: bot.fallback.clone(),
        error: None,
        saving: false,
    });
}

/// Whether the draft can be sent: a name and a model, and nothing in flight.
pub(super) fn can_save(draft: &Draft) -> bool {
    !draft.saving && !draft.name.text.trim().is_empty() && draft.spec.is_some()
}

/// Send the draft: a new Bot, or the edit on the revision it was based on.
pub(super) fn save(s: &mut UiState) {
    let Some(draft) = s.orchestration.bots.draft.as_mut() else {
        return;
    };
    if !can_save(draft) {
        return;
    }
    let mut body = serde_json::json!({
        "name": draft.name.text.trim(),
        "role": draft.role.text.trim(),
        "spec": draft.spec,
        "fallback": draft.fallback,
    });
    draft.saving = true;
    draft.error = None;
    let (kind, method, path) = match (draft.id.clone(), draft.base_rev) {
        (Some(id), base_rev) => {
            body["base_rev"] = serde_json::json!(base_rev);
            let path = format!("bots/{id}");
            (BotTicket::Update { id }, CallMethod::Put, path)
        }
        (None, _) => (BotTicket::Create, CallMethod::Post, "bots".to_string()),
    };
    send_call(s, SETTINGS_GATEWAY, kind, method, path, Some(body));
}

/// Delete this computer's Bot `id`, on the revision shown.
pub(super) fn delete(s: &mut UiState, id: &str) {
    let Some(rev) = listed(s, SETTINGS_GATEWAY)
        .iter()
        .find(|b| b.id == id)
        .map(|b| b.rev)
    else {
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
        SETTINGS_GATEWAY,
        BotTicket::Delete { id: id.to_string() },
        CallMethod::Post,
        format!("bots/{id}/delete"),
        Some(serde_json::json!({ "base_rev": rev })),
    );
}

/// Close the editor without saving.
pub(super) fn cancel(s: &mut UiState) {
    s.orchestration.bots.draft = None;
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
        let mut s = UiState::new(tx);
        s.demo = false;
        (s, rx)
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
    fn saving_a_new_bot_goes_to_this_computers_gateway_and_lists_the_answer() {
        let (mut s, mut rx) = state();
        show_computer(&mut s, "studio");
        list_local(&mut s, &mut rx, json!([]));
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
        assert_eq!((computer.as_str(), path.as_str()), ("local", "bots"));
        assert_eq!(
            body.unwrap(),
            json!({"name":"Ada","role":"Reviews Rust.","spec":{"agent":"claude","model":"opus"},"fallback":[]})
        );
        answer(&mut s, ticket, Ok(ada(1, "Reviews Rust.")));
        assert_eq!(
            listed(&s, "local")
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>(),
            ["Ada"]
        );
        assert!(listed(&s, "studio").is_empty());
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
}
