//! Cross-session and cross-agent handoff (`agent_session_handoff_v1`).
//!
//! Lets a user working in any session (without requiring Shepherd orchestration)
//! mention `@<existing session>` or `@<agent>` to continue work with bounded
//! conversation continuity from the source session, leaving a navigable handoff
//! trail notice in the source session.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::domain::{AgentPart, AgentSessionInfo, ModelRef, TimelineItem, TimelineRole, ToolCall};

/// Capability advertised in `/api/meta` when `POST /api/agent-sessions/{asid}/handoff` is available.
pub const CAPABILITY: &str = "agent_session_handoff_v1";

/// System notice `description` written into the source session timeline on handoff.
pub const HANDOFF_NOTICE_DESCRIPTION: &str = "Session handoff";

/// URL scheme embedded in handoff notice links (`muqun-session://<asid>`).
pub const SESSION_LINK_PREFIX: &str = "muqun-session://";

const HANDOFF_OPEN_TAG: &str = "<handoff_context>";
const HANDOFF_CLOSE_TAG: &str = "</handoff_context>";

const MAX_RECENT_TURNS: usize = 8;
const MAX_TURN_CHARS: usize = 560;
const MAX_TOUCHED_FILES: usize = 12;
const MAX_CONTEXT_BYTES: usize = 5_600;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HandoffSessionBody {
    pub text: String,
    #[serde(default)]
    pub client_ref: Option<String>,
    #[serde(default)]
    pub target_asid: Option<String>,
    #[serde(default)]
    pub target_agent_id: Option<String>,
    #[serde(default)]
    pub model: Option<ModelRef>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub directory: Option<String>,
    #[serde(default)]
    pub attachments: Option<Vec<String>>,
    #[serde(default)]
    pub computer_ids: Vec<String>,
    #[serde(default)]
    pub delivery: Option<String>,
    #[serde(default)]
    pub auto_approve: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffFileChange {
    pub path: String,
    pub additions: Option<u32>,
    pub deletions: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffTurn {
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedHandoffContext {
    pub source_title: String,
    pub source_asid: Option<String>,
    pub source_agent_id: Option<String>,
    pub working_directory: Option<String>,
    pub git_branch: Option<String>,
    pub changed_files: Vec<HandoffFileChange>,
    pub referenced_files: Vec<String>,
    pub turns: Vec<HandoffTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitHandoffMessage {
    pub user_text: String,
    pub context: ParsedHandoffContext,
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn count_unified_diff_stats(diff: &str) -> Option<(u32, u32)> {
    let mut add = 0_u32;
    let mut del = 0_u32;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
            continue;
        }
        if line.starts_with('+') {
            add = add.saturating_add(1);
        } else if line.starts_with('-') {
            del = del.saturating_add(1);
        }
    }
    (add > 0 || del > 0).then_some((add, del))
}

fn is_edit_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "edit"
            | "edit_file"
            | "write"
            | "write_file"
            | "multi_edit"
            | "multiedit"
            | "str_replace_editor"
            | "str_replace"
            | "apply_patch"
            | "patch"
            | "create_file"
            | "notebook_edit"
    ) || lower.ends_with("__edit_file")
        || lower.ends_with("__write_file")
}

fn estimate_tool_input_stats(input: &Value) -> Option<(u32, u32)> {
    let Value::Object(map) = input else {
        return None;
    };
    if let Some(patch) = map
        .get("patch")
        .or_else(|| map.get("diff"))
        .and_then(Value::as_str)
    {
        if let Some(stats) = count_unified_diff_stats(patch) {
            return Some(stats);
        }
    }
    let count_lines = |s: &str| -> u32 {
        if s.is_empty() {
            0
        } else {
            s.lines().count().max(1) as u32
        }
    };
    if let (Some(old_s), Some(new_s)) = (
        map.get("old_string")
            .or_else(|| map.get("oldString"))
            .or_else(|| map.get("Target"))
            .or_else(|| map.get("target"))
            .and_then(Value::as_str),
        map.get("new_string")
            .or_else(|| map.get("newString"))
            .or_else(|| map.get("Replacement"))
            .or_else(|| map.get("replacement"))
            .and_then(Value::as_str),
    ) {
        return Some((count_lines(new_s), count_lines(old_s)));
    }
    if let Some(edits) = map
        .get("edits")
        .or_else(|| map.get("Edits"))
        .and_then(Value::as_array)
    {
        let mut add = 0_u32;
        let mut del = 0_u32;
        for edit in edits {
            if let Some(o) = edit
                .get("old_string")
                .or_else(|| edit.get("oldString"))
                .or_else(|| edit.get("Target"))
                .and_then(Value::as_str)
            {
                del = del.saturating_add(count_lines(o));
            }
            if let Some(n) = edit
                .get("new_string")
                .or_else(|| edit.get("newString"))
                .or_else(|| edit.get("Replacement"))
                .and_then(Value::as_str)
            {
                add = add.saturating_add(count_lines(n));
            }
        }
        if add > 0 || del > 0 {
            return Some((add, del));
        }
    }
    if let Some(content) = map
        .get("content")
        .or_else(|| map.get("Content"))
        .and_then(Value::as_str)
    {
        return Some((count_lines(content), 0));
    }
    None
}

fn upsert_changed_file(
    changed: &mut Vec<HandoffFileChange>,
    raw_path: &str,
    stats: Option<(u32, u32)>,
) {
    let p = raw_path.trim();
    if p.is_empty() || p.len() > 260 || p.contains('\n') {
        return;
    }
    if let Some(existing) = changed.iter_mut().find(|c| c.path == p) {
        if let Some((add, del)) = stats {
            existing.additions = Some(existing.additions.unwrap_or(0).saturating_add(add));
            existing.deletions = Some(existing.deletions.unwrap_or(0).saturating_add(del));
        }
        return;
    }
    if changed.len() < MAX_TOUCHED_FILES {
        changed.push(HandoffFileChange {
            path: p.to_owned(),
            additions: stats.map(|(a, _)| a),
            deletions: stats.map(|(_, d)| d),
        });
    }
}

fn collect_tool_files(
    call: &ToolCall,
    changed: &mut Vec<HandoffFileChange>,
    referenced: &mut Vec<String>,
) {
    let is_edit = is_edit_tool_name(&call.name);
    let input_stats = if is_edit {
        estimate_tool_input_stats(&call.input)
    } else {
        None
    };

    if let Some(files) = call
        .metadata
        .as_ref()
        .and_then(|m| m.get("files"))
        .and_then(Value::as_array)
    {
        for entry in files {
            let Some(p) = entry
                .get("file")
                .or_else(|| entry.get("path"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let add = entry
                .get("additions")
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            let del = entry
                .get("deletions")
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            if add.is_some() || del.is_some() || is_edit {
                let stats = match (add, del) {
                    (None, None) => input_stats,
                    (a, d) => Some((a.unwrap_or(0), d.unwrap_or(0))),
                };
                upsert_changed_file(changed, p, stats);
            } else {
                let trimmed = p.trim();
                if !trimmed.is_empty()
                    && trimmed.len() <= 260
                    && !trimmed.contains('\n')
                    && !changed.iter().any(|c| c.path == trimmed)
                    && !referenced.iter().any(|r| r == trimmed)
                    && referenced.len() < MAX_TOUCHED_FILES
                {
                    referenced.push(trimmed.to_owned());
                }
            }
        }
    }

    if let Value::Object(map) = &call.input {
        for key in ["path", "file_path", "filePath", "file", "target_file"] {
            let Some(p) = map.get(key).and_then(Value::as_str) else {
                continue;
            };
            if is_edit {
                upsert_changed_file(changed, p, input_stats);
            } else {
                let trimmed = p.trim();
                if !trimmed.is_empty()
                    && trimmed.len() <= 260
                    && !trimmed.contains('\n')
                    && !changed.iter().any(|c| c.path == trimmed)
                    && !referenced.iter().any(|r| r == trimmed)
                    && referenced.len() < MAX_TOUCHED_FILES
                {
                    referenced.push(trimmed.to_owned());
                }
            }
        }
    }
}

fn strip_embedded_handoff_block(text: &str) -> String {
    let Some(start) = text.find(HANDOFF_OPEN_TAG) else {
        return text.trim().to_owned();
    };
    let Some(rel_end) = text[start..].find(HANDOFF_CLOSE_TAG) else {
        return text[..start].trim().to_owned();
    };
    let end = start + rel_end + HANDOFF_CLOSE_TAG.len();
    let before = text[..start].trim();
    let after = text[end..].trim();
    match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (false, true) => before.to_owned(),
        (true, false) => after.to_owned(),
        (false, false) => format!("{before}\n\n{after}"),
    }
}

/// Build a bounded `<handoff_context>` summary from the source session's metadata
/// and newest timeline items so the target session or switched agent can pick up
/// immediately without re-explaining prior context.
pub fn build_handoff_context(
    source_info: &AgentSessionInfo,
    timeline: &[TimelineItem],
) -> Option<String> {
    let mut turns_rev: Vec<(&'static str, String)> = Vec::new();
    let mut changed_files: Vec<HandoffFileChange> = Vec::new();
    let mut referenced_files: Vec<String> = Vec::new();

    for item in timeline.iter().rev() {
        if crate::tasks::transcript::is_always_hidden_row(item) {
            continue;
        }
        match &item.part {
            AgentPart::Text { text } => {
                let role = match item.role {
                    TimelineRole::User => "User",
                    TimelineRole::Assistant => "Assistant",
                    TimelineRole::System => continue,
                };
                let cleaned = strip_embedded_handoff_block(text);
                if cleaned.is_empty() {
                    continue;
                }
                if turns_rev.len() < MAX_RECENT_TURNS {
                    turns_rev.push((role, clip_chars(&cleaned, MAX_TURN_CHARS)));
                }
            }
            AgentPart::Tool(call) => {
                if changed_files.len() < MAX_TOUCHED_FILES
                    || referenced_files.len() < MAX_TOUCHED_FILES
                {
                    collect_tool_files(call, &mut changed_files, &mut referenced_files);
                }
            }
            AgentPart::ToolGroup(group) => {
                if changed_files.len() < MAX_TOUCHED_FILES
                    || referenced_files.len() < MAX_TOUCHED_FILES
                {
                    if let Some(single) = &group.single_item {
                        if let AgentPart::Tool(call) = &single.part {
                            collect_tool_files(call, &mut changed_files, &mut referenced_files);
                        }
                    }
                    if let Some(latest) = &group.latest {
                        if let AgentPart::Tool(call) = &latest.part {
                            collect_tool_files(call, &mut changed_files, &mut referenced_files);
                        }
                    }
                    for surfaced in &group.surfaced {
                        if let AgentPart::Tool(call) = &surfaced.part {
                            collect_tool_files(call, &mut changed_files, &mut referenced_files);
                        }
                    }
                }
            }
            AgentPart::Diff { file, diff } => {
                upsert_changed_file(&mut changed_files, file, count_unified_diff_stats(diff));
            }
            _ => {}
        }
        if turns_rev.len() >= MAX_RECENT_TURNS
            && (changed_files.len() + referenced_files.len()) >= MAX_TOUCHED_FILES
        {
            break;
        }
    }

    referenced_files.retain(|r| !changed_files.iter().any(|c| &c.path == r));
    turns_rev.reverse();
    let title = source_info.title.trim();
    let has_real_title = !title.is_empty() && title != source_info.asid.0;
    if turns_rev.is_empty()
        && changed_files.is_empty()
        && referenced_files.is_empty()
        && !has_real_title
    {
        return None;
    }

    let mut out = String::from("<handoff_context>\n");
    out.push_str(&format!(
        "Source session: {} (agent: {})\n",
        if has_real_title {
            format!("{title} [{}]", source_info.asid.0)
        } else {
            source_info.asid.0.clone()
        },
        if source_info.agent_id.is_empty() {
            "unknown"
        } else {
            source_info.agent_id.as_str()
        }
    ));
    if let Some(dir) = source_info.directory.as_deref().filter(|d| !d.is_empty()) {
        out.push_str(&format!("Working directory: {dir}\n"));
    }
    if let Some(branch) = source_info
        .git_info
        .as_ref()
        .and_then(|g| g.branch.as_deref())
        .filter(|b| !b.is_empty())
    {
        out.push_str(&format!("Git branch: {branch}\n"));
    }
    if !changed_files.is_empty() {
        out.push_str("Changed files:\n");
        for file in &changed_files {
            match (file.additions, file.deletions) {
                (Some(add), Some(del)) if add > 0 || del > 0 => {
                    out.push_str(&format!("- {} (+{add} -{del})\n", file.path));
                }
                _ => {
                    out.push_str(&format!("- {} (modified)\n", file.path));
                }
            }
        }
    }
    if !referenced_files.is_empty() {
        out.push_str("Referenced files:\n");
        for path in &referenced_files {
            out.push_str(&format!("- {path}\n"));
        }
    }
    if !turns_rev.is_empty() {
        out.push_str("Recent conversation:\n");
        for (role, snippet) in turns_rev {
            let line = format!("- {role}: {}\n", snippet.replace('\n', "\n  "));
            if out.len() + line.len() + 24 > MAX_CONTEXT_BYTES {
                break;
            }
            out.push_str(&line);
        }
    }
    out.push_str("</handoff_context>");
    Some(out)
}

fn parse_source_session_header(raw: &str) -> (String, Option<String>, Option<String>) {
    let mut rest = raw.trim();
    let mut agent_id = None;
    if let Some(at) = rest.rfind("(agent:") {
        let after = &rest[at + "(agent:".len()..];
        if let Some(close) = after.find(')') {
            let parsed_agent = after[..close].trim();
            if !parsed_agent.is_empty() && parsed_agent != "unknown" {
                agent_id = Some(parsed_agent.to_owned());
            }
            rest = rest[..at].trim();
        }
    }
    if let Some(open) = rest.rfind('[') {
        if let Some(close_rel) = rest[open + 1..].find(']') {
            let asid = rest[open + 1..open + 1 + close_rel].trim();
            let title = rest[..open].trim();
            if !asid.is_empty() {
                return (
                    if title.is_empty() {
                        asid.to_owned()
                    } else {
                        title.to_owned()
                    },
                    Some(asid.to_owned()),
                    agent_id,
                );
            }
        }
    }
    let fallback = rest.trim();
    let asid = (!fallback.is_empty() && !fallback.contains(' ')).then(|| fallback.to_owned());
    (fallback.to_owned(), asid, agent_id)
}

fn parse_changed_file_bullet(raw: &str) -> Option<HandoffFileChange> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(base) = trimmed.strip_suffix("(modified)") {
        let path = base.trim();
        return (!path.is_empty()).then(|| HandoffFileChange {
            path: path.to_owned(),
            additions: None,
            deletions: None,
        });
    }
    if trimmed.ends_with(')') {
        if let Some(open) = trimmed.rfind(" (+") {
            let inside = &trimmed[open + 2..trimmed.len() - 1];
            let mut parts = inside.split_whitespace();
            if let (Some(add_s), Some(del_s), None) = (parts.next(), parts.next(), parts.next()) {
                if let (Some(add_num), Some(del_num)) = (
                    add_s.strip_prefix('+').and_then(|s| s.parse::<u32>().ok()),
                    del_s.strip_prefix('-').and_then(|s| s.parse::<u32>().ok()),
                ) {
                    let path = trimmed[..open].trim();
                    if !path.is_empty() {
                        return Some(HandoffFileChange {
                            path: path.to_owned(),
                            additions: Some(add_num),
                            deletions: Some(del_num),
                        });
                    }
                }
            }
        }
    }
    Some(HandoffFileChange {
        path: trimmed.to_owned(),
        additions: None,
        deletions: None,
    })
}

/// Split a delivered user prompt into the user's own typed instruction and a
/// structured [`ParsedHandoffContext`] when `<handoff_context>…</handoff_context>`
/// is present. Supports both multi-line bullet lists and legacy single-line
/// comma-separated `Referenced files:`.
pub fn split_handoff_context(text: &str) -> Option<SplitHandoffMessage> {
    let start = text.find(HANDOFF_OPEN_TAG)?;
    let rel_end = text[start..].find(HANDOFF_CLOSE_TAG)?;
    let inner = &text[start + HANDOFF_OPEN_TAG.len()..start + rel_end];
    let after = &text[start + rel_end + HANDOFF_CLOSE_TAG.len()..];
    let before = text[..start].trim();
    let after_trimmed = after.trim();
    let user_text = match (before.is_empty(), after_trimmed.is_empty()) {
        (true, true) => String::new(),
        (false, true) => before.to_owned(),
        (true, false) => after_trimmed.to_owned(),
        (false, false) => format!("{before}\n\n{after_trimmed}"),
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Header,
        ChangedFiles,
        ReferencedFiles,
        Conversation,
    }

    let mut ctx = ParsedHandoffContext::default();
    let mut section = Section::Header;

    for raw_line in inner.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Source session:") {
            let (title, asid, agent_id) = parse_source_session_header(rest);
            ctx.source_title = title;
            ctx.source_asid = asid;
            ctx.source_agent_id = agent_id;
            section = Section::Header;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Working directory:") {
            let dir = rest.trim();
            if !dir.is_empty() {
                ctx.working_directory = Some(dir.to_owned());
            }
            section = Section::Header;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Git branch:") {
            let branch = rest.trim();
            if !branch.is_empty() {
                ctx.git_branch = Some(branch.to_owned());
            }
            section = Section::Header;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Changed files:") {
            section = Section::ChangedFiles;
            let inline = rest.trim();
            if !inline.is_empty() {
                for item in inline.split(',') {
                    if let Some(parsed) = parse_changed_file_bullet(item) {
                        ctx.changed_files.push(parsed);
                    }
                }
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Referenced files:") {
            section = Section::ReferencedFiles;
            let inline = rest.trim();
            if !inline.is_empty() {
                for item in inline.split(',') {
                    let p = item.trim();
                    if !p.is_empty() && !ctx.referenced_files.iter().any(|e| e == p) {
                        ctx.referenced_files.push(p.to_owned());
                    }
                }
            }
            continue;
        }
        if trimmed == "Recent conversation:" {
            section = Section::Conversation;
            continue;
        }

        match section {
            Section::ChangedFiles => {
                if let Some(bullet) = trimmed.strip_prefix("- ") {
                    if let Some(parsed) = parse_changed_file_bullet(bullet) {
                        ctx.changed_files.push(parsed);
                    }
                }
            }
            Section::ReferencedFiles => {
                if let Some(bullet) = trimmed.strip_prefix("- ") {
                    let p = bullet.trim();
                    if !p.is_empty() && !ctx.referenced_files.iter().any(|e| e == p) {
                        ctx.referenced_files.push(p.to_owned());
                    }
                }
            }
            Section::Conversation => {
                if let Some(user_line) = trimmed.strip_prefix("- User:") {
                    ctx.turns.push(HandoffTurn {
                        role: "user".into(),
                        text: user_line.trim().to_owned(),
                    });
                } else if let Some(asst_line) = trimmed.strip_prefix("- Assistant:") {
                    ctx.turns.push(HandoffTurn {
                        role: "assistant".into(),
                        text: asst_line.trim().to_owned(),
                    });
                } else if raw_line.starts_with("  ") {
                    if let Some(last) = ctx.turns.last_mut() {
                        if !last.text.is_empty() {
                            last.text.push('\n');
                        }
                        last.text.push_str(trimmed);
                    }
                }
            }
            Section::Header => {}
        }
    }

    Some(SplitHandoffMessage {
        user_text,
        context: ctx,
    })
}

/// Format a file path relative to `working_directory` into `(basename, compact_dir)`
/// so long workspace or worktree prefixes do not drown out the file name.
pub fn shorten_handoff_path(
    path: &str,
    working_directory: Option<&str>,
) -> (String, Option<String>) {
    let mut rel = path.trim();
    if let Some(wd) = working_directory.map(str::trim).filter(|d| !d.is_empty()) {
        let wd_trimmed = wd.trim_end_matches(['/', '\\']);
        if let Some(stripped) = rel.strip_prefix(wd_trimmed) {
            rel = stripped.trim_start_matches(['/', '\\']);
        }
    }
    if let Some(wt_rest) = rel.strip_prefix(".git/fizzyx/worktrees/") {
        rel = wt_rest;
    }
    let basename = rel
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(rel)
        .to_owned();
    let dir = rel
        .strip_suffix(&basename)
        .map(|d| d.trim_end_matches(['/', '\\']))
        .filter(|d| !d.is_empty())
        .map(str::to_owned);
    (basename, dir)
}

/// Assemble the prompt sent over the wire to the target session/agent.
pub fn format_handoff_wire_prompt(
    user_text: &str,
    handoff_context: Option<&str>,
    computer_context: Option<&str>,
) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let trimmed = user_text.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed);
    }
    if let Some(ctx) = handoff_context.filter(|c| !c.trim().is_empty()) {
        parts.push(ctx);
    }
    if let Some(comp) = computer_context.filter(|c| !c.trim().is_empty()) {
        parts.push(comp);
    }
    parts.join("\n\n")
}

/// Format the outgoing system notice stored in the source session timeline,
/// embedding a `muqun-session://<target_asid>` link that Desktop and Mobile App
/// render as an interactive session-jump card.
pub fn format_outgoing_handoff_notice(
    target_info: &AgentSessionInfo,
    created_new: bool,
    instruction: &str,
) -> String {
    let agent = if target_info.agent_id.is_empty() {
        "agent"
    } else {
        target_info.agent_id.as_str()
    };
    let title = target_info.title.trim();
    let target_label = if created_new || title.is_empty() || title == target_info.asid.0 {
        format!("@{agent}")
    } else {
        format!("{title} (@{agent})")
    };
    let action = if created_new {
        "Switched to"
    } else {
        "Handed off to"
    };
    let excerpt = clip_chars(instruction, 140).replace('\n', " ");
    if excerpt.is_empty() {
        format!(
            "{action} **{target_label}** · [Open session]({SESSION_LINK_PREFIX}{})",
            target_info.asid.0
        )
    } else {
        format!(
            "{action} **{target_label}**: {excerpt}\n\n[Open session]({SESSION_LINK_PREFIX}{})",
            target_info.asid.0
        )
    }
}

/// Extract `(summary_markdown, target_asid)` from a handoff system notice row if it
/// carries a `muqun-session://<asid>` link.
pub fn parse_handoff_link(description: Option<&str>, text: &str) -> Option<(String, String)> {
    if description != Some(HANDOFF_NOTICE_DESCRIPTION) && !text.contains(SESSION_LINK_PREFIX) {
        return None;
    }
    let idx = text.find(SESSION_LINK_PREFIX)?;
    let after = &text[idx + SESSION_LINK_PREFIX.len()..];
    let end = after
        .find([')', ' ', '\n', '\r', '\t'])
        .unwrap_or(after.len());
    let asid = after[..end].trim();
    if asid.is_empty() {
        return None;
    }
    let before_link = text[..idx]
        .trim_end()
        .trim_end_matches('(')
        .trim_end_matches("[Open session]")
        .trim_end()
        .trim_end_matches('·')
        .trim();
    Some((before_link.to_owned(), asid.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::domain::{
        AgentSessionId, AgentSessionStatus, SessionGitInfo, ToolCallStatus,
    };
    use serde_json::json;

    fn sample_info(asid: &str, agent: &str, title: &str) -> AgentSessionInfo {
        let mut info: AgentSessionInfo = serde_json::from_value(json!({
            "asid": asid,
            "agent_id": agent,
            "title": title,
            "directory": "/work/repo",
            "status": "idle",
            "updated_ms": 100
        }))
        .unwrap();
        info.status = AgentSessionStatus::Idle;
        info.git_info = Some(SessionGitInfo {
            sha: None,
            branch: Some("feat/handoff".into()),
            origin_url: None,
            ..Default::default()
        });
        info
    }

    #[test]
    fn build_handoff_context_separates_changed_diffs_referenced_files_and_turns() {
        let source = sample_info("s-src", "claude", "Design auth flow");
        let timeline = vec![
            TimelineItem {
                id: "1".into(),
                message_id: "m1".into(),
                role: TimelineRole::User,
                part: AgentPart::Text {
                    text: "Inspect auth middleware".into(),
                },
                seq: 1,
                updated_ms: 1,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
            TimelineItem {
                id: "2".into(),
                message_id: "m2".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Tool(ToolCall {
                    id: "tc1".into(),
                    name: "read_file".into(),
                    title: None,
                    input: json!({"path": "src/auth.rs"}),
                    output: None,
                    content: None,
                    metadata: None,
                    state: ToolCallStatus::Completed,
                    status: ToolCallStatus::Completed,
                    error: None,
                    child_session_id: None,
                    background: false,
                    input_partial: None,
                    truncated: false,
                    time: Default::default(),
                }),
                seq: 2,
                updated_ms: 2,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
            TimelineItem {
                id: "3".into(),
                message_id: "m2".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Diff {
                    file: "src/rotation.rs".into(),
                    diff: "--- a/src/rotation.rs\n+++ b/src/rotation.rs\n@@ -1,2 +1,4 @@\n-old();\n+new_a();\n+new_b();\n+new_c();\n".into(),
                },
                seq: 3,
                updated_ms: 3,
                ordinal: 1,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
            TimelineItem {
                id: "4".into(),
                message_id: "m2".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Text {
                    text: "Token refresh needs a mutex around rotation.".into(),
                },
                seq: 4,
                updated_ms: 4,
                ordinal: 2,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            },
        ];

        let ctx = build_handoff_context(&source, &timeline).expect("context");
        assert!(ctx.contains("Design auth flow [s-src] (agent: claude)"));
        assert!(ctx.contains("Working directory: /work/repo"));
        assert!(ctx.contains("Git branch: feat/handoff"));
        assert!(ctx.contains("Changed files:\n- src/rotation.rs (+3 -1)"));
        assert!(ctx.contains("Referenced files:\n- src/auth.rs"));
        assert!(ctx.contains("- User: Inspect auth middleware"));
        assert!(ctx.contains("- Assistant: Token refresh needs a mutex around rotation."));

        let wire = format_handoff_wire_prompt("Verify this fix", Some(&ctx), None);
        let split = split_handoff_context(&wire).expect("split");
        assert_eq!(split.user_text, "Verify this fix");
        assert_eq!(split.context.source_title, "Design auth flow");
        assert_eq!(split.context.source_asid.as_deref(), Some("s-src"));
        assert_eq!(split.context.source_agent_id.as_deref(), Some("claude"));
        assert_eq!(
            split.context.working_directory.as_deref(),
            Some("/work/repo")
        );
        assert_eq!(split.context.git_branch.as_deref(), Some("feat/handoff"));
        assert_eq!(
            split.context.changed_files,
            vec![HandoffFileChange {
                path: "src/rotation.rs".into(),
                additions: Some(3),
                deletions: Some(1),
            }]
        );
        assert_eq!(split.context.referenced_files, vec!["src/auth.rs"]);
        assert_eq!(split.context.turns.len(), 2);
    }

    #[test]
    fn split_handoff_context_parses_legacy_inline_referenced_files_and_shortens_paths() {
        let legacy = "去验证一下这个最新的改动？ 只是验证\n\n<handoff_context>\nSource session: 系统账务插件 [2ec5faa7-6528-4dad-afa8-96c757388a11] (agent: claude)\nWorking directory: /home/ryu/Work/osuki\nReferenced files: /home/ryu/Work/osuki/.git/fizzyx/cards/982.md, /home/ryu/Work/osuki/.git/fizzyx/worktrees/feature-982-erp-close/plugins/aftersale/usecase.ts\nRecent conversation:\n- User: 检查售后关闭逻辑\n- Assistant: 已更新并发单测\n</handoff_context>";
        let split = split_handoff_context(legacy).expect("legacy split");
        assert_eq!(split.user_text, "去验证一下这个最新的改动？ 只是验证");
        assert_eq!(split.context.source_title, "系统账务插件");
        assert_eq!(
            split.context.source_asid.as_deref(),
            Some("2ec5faa7-6528-4dad-afa8-96c757388a11")
        );
        assert_eq!(split.context.source_agent_id.as_deref(), Some("claude"));
        assert_eq!(split.context.referenced_files.len(), 2);
        let (base, dir) = shorten_handoff_path(
            &split.context.referenced_files[1],
            split.context.working_directory.as_deref(),
        );
        assert_eq!(base, "usecase.ts");
        assert_eq!(
            dir.as_deref(),
            Some("feature-982-erp-close/plugins/aftersale")
        );
    }

    #[test]
    fn outgoing_notice_roundtrips_through_parse_handoff_link() {
        let mut target = sample_info("s-dst-42", "codex", "Implement auth fix");
        target.asid = AgentSessionId("s-dst-42".into());
        let notice = format_outgoing_handoff_notice(&target, false, "Implement the rotation lock");
        let (summary, parsed_asid) =
            parse_handoff_link(Some(HANDOFF_NOTICE_DESCRIPTION), &notice).expect("link");
        assert_eq!(parsed_asid, "s-dst-42");
        assert!(summary.contains("Handed off to **Implement auth fix (@codex)**"));
        assert!(summary.contains("Implement the rotation lock"));
    }
}
