//! What a message to the Lead is: work for a run, or conversation.
#![allow(dead_code)]

/// How a message is routed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Intake {
    Work,
    Conversational,
}

/// Stub until the `intake` track: everything is work.
pub(crate) fn classify(_text: &str) -> Intake {
    Intake::Work
}

/// Detect clearly lightweight conversational / read-only prompts so we avoid
/// burning extra review tokens on pure questions.
pub fn is_lightweight_query(goal: &str) -> bool {
    let trimmed = goal.trim();
    if trimmed.is_empty() || trimmed.len() > 260 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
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
    if EDIT_VERBS
        .iter()
        .any(|v| lower.contains(v) || trimmed.contains(v))
    {
        return false;
    }
    if trimmed.ends_with('?') || trimmed.ends_with('？') {
        return true;
    }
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
    QUERY_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p) || trimmed.starts_with(p))
}
