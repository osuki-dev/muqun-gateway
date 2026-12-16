//! What a message to the Lead is: work for a run, or conversation.

use rusqlite::{params, OptionalExtension};
use sha2::{Digest as _, Sha256};

use crate::platform::store::sqlite::SqliteStore;

/// How a message is routed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Intake {
    Work,
    Conversational,
}

/// Whether `text` is work for a run or a question to answer in the
/// conversation. A wrong `Conversational` skips verification and review, so
/// anything in doubt is `Work`: an edit request anywhere in the text wins over
/// every sign of a question, and text with no sign of a question is work.
pub(crate) fn classify(text: &str) -> Intake {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 260 {
        return Intake::Work;
    }
    let lower = trimmed.to_lowercase();
    if opens_with_request(&lower)
        || EDIT_VERBS
            .iter()
            .chain(EDIT_PHRASES)
            .any(|verb| lower.contains(verb))
    {
        return Intake::Work;
    }
    let question = trimmed.ends_with('?')
        || trimmed.ends_with('\u{ff1f}')
        || QUERY_PREFIXES.iter().any(|prefix| {
            if prefix.is_ascii() {
                lower.starts_with(prefix)
            } else {
                // A question word in these languages sits inside the sentence.
                lower.contains(prefix)
            }
        })
        || QUERY_PHRASES.iter().any(|phrase| lower.contains(phrase));
    if question {
        Intake::Conversational
    } else {
        Intake::Work
    }
}

/// Whether lowercased, trimmed `lower` opens as a request ("can you ...",
/// "please ..."): a request is work whatever it ends with.
fn opens_with_request(lower: &str) -> bool {
    const OPENERS: &[&str] = &["can you", "could you", "would you", "will you", "please"];
    // Leading quotes, brackets, mentions (`@name`) and other marks do not
    // count, nor does repeated whitespace.
    let mut rest = lower;
    loop {
        rest = rest.trim_start();
        if let Some(mention) = rest.strip_prefix('@') {
            rest = mention.trim_start_matches(|c: char| !c.is_whitespace());
        } else if rest.starts_with(|c: char| !c.is_alphanumeric()) {
            rest = rest.trim_start_matches(|c: char| {
                !c.is_alphanumeric() && !c.is_whitespace() && c != '@'
            });
        } else {
            break;
        }
    }
    let words = rest.split_whitespace().collect::<Vec<_>>().join(" ");
    OPENERS.iter().any(|opener| {
        words
            .strip_prefix(opener)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric()))
    })
}

/// Words that ask for a change. Matched anywhere in the lowercased text.
const EDIT_VERBS: &[&str] = &[
    "fix",
    "implement",
    "refactor",
    "add ",
    "create ",
    "delete ",
    "remove ",
    "update ",
    "change ",
    "edit ",
    "build ",
    "write ",
    "修复",
    "修改",
    "重构",
    "实现",
    "新增",
    "添加",
    "加上",
    "删除",
    "优化",
    "改造",
    "写一个",
    "帮我改",
    "帮我修",
    "帮我做",
    "做出来",
];

/// More requests for a change, which only `classify` reads.
const EDIT_PHRASES: &[&str] = &["去改", "去修", "补齐", "补全", "替换"];

/// How a question starts. ASCII entries must start the text; the others may
/// appear anywhere in it (`classify`).
const QUERY_PREFIXES: &[&str] = &[
    "what ",
    "why ",
    "how ",
    "where ",
    "which ",
    "explain ",
    "summarize ",
    "describe ",
    "为什么",
    "怎么",
    "怎样",
    "在哪",
    "哪里",
    "是什么",
    "有什么",
    "分析一下",
    "研究一下",
    "解释",
    "总结",
    "汇总",
];

/// More signs of a question anywhere in the text, which only `classify` reads.
const QUERY_PHRASES: &[&str] = &[
    "改了什么",
    "还差哪些",
    "还有哪些",
    "什么问题",
    "看看",
    "查一下",
    "是不是",
    "会不会",
    "有没有",
];

/// Detect clearly lightweight conversational / read-only prompts so we avoid
/// burning extra review tokens on pure questions.
pub fn is_lightweight_query(goal: &str) -> bool {
    let trimmed = goal.trim();
    if trimmed.is_empty() || trimmed.len() > 260 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if opens_with_request(&lower)
        || EDIT_VERBS
            .iter()
            .any(|v| lower.contains(v) || trimmed.contains(v))
    {
        return false;
    }
    if trimmed.ends_with('?') || trimmed.ends_with('？') {
        return true;
    }
    QUERY_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p) || trimmed.starts_with(p))
}

/// How the start route took a message (`POST /api/orchestrations`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Routed {
    Plain,
    /// A requirement for this run.
    Requirement(String),
    Run,
}

/// A message's routing as first recorded under its `client_ref`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Recorded {
    pub body_hash: String,
    pub routed: Routed,
}

/// How long a routing stays answerable by its `client_ref`.
const KEEP_MS: u64 = 24 * 60 * 60 * 1000;

/// The hash a repeat is compared by. Object keys serialise in order, so the
/// same body always hashes the same.
pub(crate) fn body_hash(body: &serde_json::Value) -> String {
    hex::encode(Sha256::digest(body.to_string().as_bytes()))
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Recorded> {
    let (body_hash, routed, run_id): (String, String, Option<String>) =
        (row.get(0)?, row.get(1)?, row.get(2)?);
    let routed = match (routed.as_str(), run_id) {
        ("plain", _) => Routed::Plain,
        ("requirement", Some(run_id)) => Routed::Requirement(run_id),
        _ => Routed::Run,
    };
    Ok(Recorded { body_hash, routed })
}

/// The routing recorded for `client_ref` of `owner` in the last 24 hours.
pub(crate) async fn recorded(
    db: &SqliteStore,
    owner: &str,
    client_ref: &str,
) -> anyhow::Result<Option<Recorded>> {
    let (owner, client_ref) = (owner.to_owned(), client_ref.to_owned());
    let since = crate::tasks::domain::now_ms().saturating_sub(KEEP_MS) as i64;
    db.call(move |db| {
        Ok(db
            .query_row(
                "SELECT body_hash,routed,run_id FROM orchestration_intake_refs
                 WHERE owner=?1 AND client_ref=?2 AND at_ms>=?3",
                params![owner, client_ref, since],
                row,
            )
            .optional()?)
    })
    .await
}

/// Record `routed` for `client_ref` before acting on it, and answer what is
/// recorded: the first routing wins, so of two racing requests both act on
/// the same one. Rows older than 24 hours are dropped first.
pub(crate) async fn record(
    db: &SqliteStore,
    owner: &str,
    client_ref: &str,
    body_hash: &str,
    routed: &Routed,
) -> anyhow::Result<Recorded> {
    let (owner, client_ref, body_hash) = (
        owner.to_owned(),
        client_ref.to_owned(),
        body_hash.to_owned(),
    );
    let (kind, run_id) = match routed {
        Routed::Plain => ("plain", None),
        Routed::Requirement(run_id) => ("requirement", Some(run_id.clone())),
        Routed::Run => ("run", None),
    };
    let now = crate::tasks::domain::now_ms();
    db.call(move |db| {
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM orchestration_intake_refs WHERE at_ms<?1",
            params![now.saturating_sub(KEEP_MS) as i64],
        )?;
        tx.execute(
            "INSERT INTO orchestration_intake_refs(owner,client_ref,body_hash,routed,run_id,at_ms)
             VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(owner,client_ref) DO NOTHING",
            params![owner, client_ref, body_hash, kind, run_id, now as i64],
        )?;
        let stored = tx.query_row(
            "SELECT body_hash,routed,run_id FROM orchestration_intake_refs
             WHERE owner=?1 AND client_ref=?2",
            params![owner, client_ref],
            row,
        )?;
        tx.commit()?;
        Ok(stored)
    })
    .await
}

/// Drop a recorded `run` for `client_ref` whose run was never reserved.
pub(crate) async fn drop_unreserved(
    db: &SqliteStore,
    owner: &str,
    client_ref: &str,
) -> anyhow::Result<()> {
    let (owner, client_ref) = (owner.to_owned(), client_ref.to_owned());
    db.call(move |db| {
        db.execute(
            "DELETE FROM orchestration_intake_refs
             WHERE owner=?1 AND client_ref=?2 AND routed='run'",
            params![owner, client_ref],
        )?;
        Ok(())
    })
    .await
}

/// Hand the Lead of `run` over to `to` at dispatch. The new state, and when
/// the gateway named the Lead (`names_lead`) the request naming `to`, are
/// stored together as the run's next revision before `run` changes, so the
/// store never holds one without the other.
pub(crate) async fn take_over(
    db: &SqliteStore,
    run: &mut super::Run,
    to: &super::ReviewerSpec,
    names_lead: bool,
) -> anyhow::Result<()> {
    let mut state = run.state.clone();
    state.active_coder = Some(to.clone());
    state.coder_asid = None;
    let mut request = run.request.clone();
    if names_lead {
        request.coordinator = to.agent.clone();
        request.model = to.model.clone();
        request.variant = to.variant.clone();
        request.machine = to.machine.clone().or(request.machine.take());
    }
    // Its attention as of this revision, as every commit records it: the
    // run has no task tree before its dispatch.
    let mut next = super::Run {
        state,
        request,
        ..run.clone()
    };
    super::attention::record(&mut next, &[]);
    let rev = super::store::commit_lead(
        db,
        run.id.clone(),
        next.request.clone(),
        next.state.clone(),
        "lead_taken_over",
    )
    .await?;
    *run = super::Run { rev, ..next };
    Ok(())
}
