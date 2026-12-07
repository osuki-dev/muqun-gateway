//! What a message to the Lead is: work for a run, or conversation.
#![allow(dead_code)]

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
    if EDIT_VERBS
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
    if EDIT_VERBS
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
