use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::permission::PermissionRequest;
use super::session::AgentErrorInfo;
use super::timeline::{
    display_class, item_wire_bytes, kind_rank, AgentPart, TimelineDisplayClass, TimelineItem,
    TimelineRole, ToolCall, ToolCallStatus,
};

/// Maximum wire footprint of a single-item run that is embedded verbatim in
/// [`ToolGroup::single_item`] so Desktop and Mobile App can render single-call
/// rows without an extra round-trip.
pub const MAX_SINGLE_ITEM_WIRE_BYTES: usize = 16 * 1024;

/// Maximum character length kept per string field inside [`ToolGroup::latest`].
const MAX_HEADER_FIELD_CHARS: usize = 256;

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolGroup {
    /// Stable group identifier: `format!("grp_{}", first_item.id)`.
    pub group_id: String,
    pub first_item_id: String,
    pub last_item_id: String,
    /// `kind_rank(&first_item.part)` so `TimelineItem::sort_key()` sorts this
    /// group at the exact position of `first_item` (e.g. `0` when starting with
    /// `Reasoning` at ordinal 0, keeping it strictly before `Text` at rank `1`!).
    #[serde(default)]
    pub sort_rank: u8,
    /// Calls (`Tool` non-question, `Shell`, `Diff`, `Todo` — NOT `Reasoning`).
    pub calls: u32,
    /// `Reasoning` items inside the run.
    pub thoughts: u32,
    /// Total visible activity items (`calls + thoughts`).
    pub item_count: u32,
    /// Failed call count.
    pub failed: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_failed_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub latest_failed: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub running: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub added: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub removed: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<Box<TimelineItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_item: Option<Box<TimelineItem>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub surfaced: Vec<TimelineItem>,
}

pub fn tool_group_id(first_item_id: &str) -> String {
    format!("grp_{first_item_id}")
}

pub fn strip_tool_group_prefix(group_id: &str) -> &str {
    group_id.strip_prefix("grp_").unwrap_or(group_id)
}

/// Whether one activity item is still running.
pub fn is_activity_running(item: &TimelineItem) -> bool {
    match &item.part {
        AgentPart::Tool(call) => matches!(
            call.state,
            ToolCallStatus::Pending | ToolCallStatus::Streaming | ToolCallStatus::Running
        ),
        AgentPart::Shell { status, .. } => status == "running" || status == "pending",
        _ => false,
    }
}

fn is_shell_tool(call: &ToolCall) -> bool {
    let lower = call.name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "shell"
            | "bash"
            | "terminal"
            | "run"
            | "exec_command"
            | "local_shell"
            | "bashoutput"
            | "run_command"
            | "run_shell_command"
            | "execute_command"
            | "shell_command"
    ) {
        return true;
    }
    if matches!(lower.as_str(), "execute" | "code") {
        if let Some(rec) = tool_input_object(call) {
            if rec.contains_key("command") {
                return true;
            }
        }
    }
    false
}

fn tool_input_object(call: &ToolCall) -> Option<&Map<String, Value>> {
    let map = call.input.as_object()?;
    if let Some(Value::Object(args)) = map.get("arguments") {
        return Some(args);
    }
    Some(map)
}

fn parse_exit_code_from_text(text: &str) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("command exited with code ")?;
    let rest = &text[idx + "command exited with code ".len()..];
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits.parse().ok()
}

fn parse_exit_code_from_value(value: &Value, depth: usize) -> Option<i64> {
    if depth >= 5 {
        return None;
    }
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            if (trimmed.starts_with('{') && trimmed.ends_with('}'))
                || (trimmed.starts_with('[') && trimmed.ends_with(']'))
            {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    if let Some(code) = parse_exit_code_from_value(&parsed, depth + 1) {
                        return Some(code);
                    }
                }
            }
            parse_exit_code_from_text(s)
        }
        Value::Array(items) => items
            .iter()
            .find_map(|entry| parse_exit_code_from_value(entry, depth + 1)),
        Value::Object(rec) => rec
            .get("exitCode")
            .or_else(|| rec.get("exit_code"))
            .or_else(|| rec.get("exit"))
            .and_then(Value::as_i64)
            .or_else(|| {
                rec.get("output")
                    .and_then(|v| parse_exit_code_from_value(v, depth + 1))
            })
            .or_else(|| {
                rec.get("content")
                    .and_then(|v| parse_exit_code_from_value(v, depth + 1))
            })
            .or_else(|| {
                rec.get("text")
                    .and_then(|v| parse_exit_code_from_value(v, depth + 1))
            }),
        _ => None,
    }
}

/// Whether one activity item failed (tool failure, error payload, shell
/// non-zero exit / timeout, or `execute` `isError == true`).
pub fn is_activity_failed(item: &TimelineItem) -> bool {
    match &item.part {
        AgentPart::Tool(call) => {
            if call.state == ToolCallStatus::Failed || call.error.is_some() {
                return true;
            }
            if let Some(meta) = call.metadata.as_ref().and_then(Value::as_object) {
                if meta.get("isError") == Some(&Value::Bool(true))
                    || meta.get("is_error") == Some(&Value::Bool(true))
                    || meta.get("timedOut") == Some(&Value::Bool(true))
                    || meta.get("timeout") == Some(&Value::Bool(true))
                    || meta.get("status").and_then(Value::as_str) == Some("timeout")
                {
                    return true;
                }
                if let Some(exit) = meta
                    .get("exit")
                    .or_else(|| meta.get("exitCode"))
                    .or_else(|| meta.get("exit_code"))
                    .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                {
                    if exit != 0 {
                        return true;
                    }
                }
            }
            if is_shell_tool(call) {
                let exit = call
                    .content
                    .as_ref()
                    .and_then(|c| parse_exit_code_from_value(c, 0))
                    .or_else(|| {
                        call.output
                            .as_ref()
                            .and_then(|o| parse_exit_code_from_value(o, 0))
                    });
                if exit.is_some_and(|code| code != 0) {
                    return true;
                }
            }
            false
        }
        AgentPart::Shell { status, exit, .. } => {
            status == "timeout"
                || (status != "running"
                    && status != "pending"
                    && exit.is_some_and(|code| code != 0.0))
        }
        _ => false,
    }
}

fn count_unified_diff_lines(patch: &str) -> (u32, u32) {
    let mut added = 0u32;
    let mut removed = 0u32;
    for line in patch.lines() {
        if line.starts_with('+') && !line.starts_with("+++") {
            added = added.saturating_add(1);
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed = removed.saturating_add(1);
        }
    }
    (added, removed)
}

fn count_text_lines(text: &str) -> u32 {
    if text.is_empty() {
        0
    } else {
        text.lines().count() as u32
    }
}

fn count_apply_patch_lines(text: &str) -> Option<(u32, u32)> {
    let mut in_section = false;
    let mut saw_section = false;
    let mut added = 0u32;
    let mut removed = 0u32;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("*** ") {
            let lower = rest.trim_start().to_ascii_lowercase();
            if lower.starts_with("add file:")
                || lower.starts_with("update file:")
                || lower.starts_with("delete file:")
                || lower.starts_with("move file:")
            {
                in_section = true;
                saw_section = true;
                continue;
            }
            if lower.starts_with("end patch") {
                in_section = false;
            }
            continue;
        }
        if in_section {
            if line.starts_with('+') && !line.starts_with("+++") {
                added = added.saturating_add(1);
            } else if line.starts_with('-') && !line.starts_with("---") {
                removed = removed.saturating_add(1);
            }
        }
    }
    saw_section.then_some((added, removed))
}

fn pick_str<'a>(rec: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| {
        rec.get(*k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    })
}

fn tool_diff_counts(call: &ToolCall) -> (u32, u32) {
    if let Some(meta) = call.metadata.as_ref().and_then(Value::as_object) {
        if let Some(files) = meta.get("files").and_then(Value::as_array) {
            let mut total_add = 0u32;
            let mut total_rem = 0u32;
            let mut found = false;
            for entry in files {
                let Some(rec) = entry.as_object() else {
                    continue;
                };
                if let (Some(a), Some(d)) = (
                    rec.get("additions").and_then(Value::as_u64),
                    rec.get("deletions").and_then(Value::as_u64),
                ) {
                    total_add = total_add.saturating_add(a as u32);
                    total_rem = total_rem.saturating_add(d as u32);
                    found = true;
                } else if let Some(patch) =
                    pick_str(rec, &["patch", "diff"]).filter(|p| !p.trim().is_empty())
                {
                    let (a, d) = count_unified_diff_lines(patch);
                    total_add = total_add.saturating_add(a);
                    total_rem = total_rem.saturating_add(d);
                    found = true;
                }
            }
            if found {
                return (total_add, total_rem);
            }
        }
        if let (Some(a), Some(d)) = (
            meta.get("additions").and_then(Value::as_u64),
            meta.get("deletions").and_then(Value::as_u64),
        ) {
            return (a as u32, d as u32);
        }
        if let Some(patch) = pick_str(meta, &["diff", "patch"]).filter(|p| !p.trim().is_empty()) {
            return count_unified_diff_lines(patch);
        }
    }

    // ACP structured diff blocks in `content[]`.
    if let Some(blocks) = call.content.as_ref().and_then(Value::as_array) {
        let mut total_add = 0u32;
        let mut total_rem = 0u32;
        let mut found = false;
        for block in blocks {
            let Some(rec) = block.as_object() else {
                continue;
            };
            if rec.get("type").and_then(Value::as_str) == Some("diff") {
                if let Some(patch) = pick_str(rec, &["diff", "patch"]) {
                    let (a, d) = count_unified_diff_lines(patch);
                    total_add = total_add.saturating_add(a);
                    total_rem = total_rem.saturating_add(d);
                    found = true;
                } else {
                    let old = rec
                        .get("oldText")
                        .or_else(|| rec.get("old_text"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let new = rec
                        .get("newText")
                        .or_else(|| rec.get("new_text"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !old.is_empty() || !new.is_empty() {
                        total_add = total_add.saturating_add(count_text_lines(new));
                        total_rem = total_rem.saturating_add(count_text_lines(old));
                        found = true;
                    }
                }
            }
        }
        if found {
            return (total_add, total_rem);
        }
    }

    let lower = call.name.trim().to_ascii_lowercase();
    let Some(rec) = tool_input_object(call) else {
        return (0, 0);
    };
    if matches!(
        lower.as_str(),
        "edit"
            | "multiedit"
            | "str_replace"
            | "str_replace_editor"
            | "notebookedit"
            | "edit_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "fs_edit"
    ) {
        let old = rec
            .get("oldString")
            .or_else(|| rec.get("old_string"))
            .or_else(|| rec.get("oldStr"))
            .or_else(|| rec.get("old_str"))
            .or_else(|| rec.get("old_text"))
            .or_else(|| rec.get("oldText"))
            .or_else(|| rec.get("Target"))
            .or_else(|| rec.get("target"))
            .or_else(|| rec.get("search"))
            .or_else(|| rec.get("originalContent"))
            .or_else(|| rec.get("original_content"))
            .and_then(Value::as_str);
        let new = rec
            .get("newString")
            .or_else(|| rec.get("new_string"))
            .or_else(|| rec.get("newStr"))
            .or_else(|| rec.get("new_str"))
            .or_else(|| rec.get("new_text"))
            .or_else(|| rec.get("newText"))
            .or_else(|| rec.get("Replacement"))
            .or_else(|| rec.get("replacement"))
            .or_else(|| rec.get("replace"))
            .or_else(|| rec.get("newContent"))
            .or_else(|| rec.get("new_content"))
            .and_then(Value::as_str);
        if old.is_some() || new.is_some() {
            return (
                count_text_lines(new.unwrap_or("")),
                count_text_lines(old.unwrap_or("")),
            );
        }
    } else if matches!(lower.as_str(), "patch" | "apply_patch") {
        if let Some(patch_text) = pick_str(rec, &["patchText", "patch_text", "patch", "input"]) {
            if let Some(counts) = count_apply_patch_lines(patch_text) {
                return counts;
            }
            return count_unified_diff_lines(patch_text);
        }
    } else if matches!(
        lower.as_str(),
        "write" | "create" | "new_file" | "write_file" | "write_to_file"
    ) {
        if let Some(content) = rec
            .get("content")
            .or_else(|| rec.get("Content"))
            .or_else(|| rec.get("CodeContent"))
            .or_else(|| rec.get("file_text"))
            .and_then(Value::as_str)
        {
            return (count_text_lines(content), 0);
        }
    }
    (0, 0)
}

/// Diff `(added, removed)` line counts contributed by a single non-failed item.
pub fn activity_diff_counts(item: &TimelineItem) -> (u32, u32) {
    if is_activity_failed(item) {
        return (0, 0);
    }
    match &item.part {
        AgentPart::Diff { diff, .. } => count_unified_diff_lines(diff),
        AgentPart::Tool(call) => tool_diff_counts(call),
        _ => (0, 0),
    }
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or(text)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => text[..byte_idx].to_owned(),
        None => text.to_owned(),
    }
}

const TARGET_INPUT_KEYS: &[&str] = &[
    "command",
    "CommandLine",
    "cmd",
    "file_path",
    "path",
    "filePath",
    "TargetFile",
    "Path",
    "file",
    "AbsolutePath",
    "pattern",
    "query",
    "literal",
    "glob_pattern",
    "url",
    "goal",
    "skill",
    "skillID",
    "skill_id",
    "skillId",
    "id",
    "name",
    "tool",
    "server",
    "machine",
    "description",
    "toolSummary",
    "operation",
    "agent",
    "agentID",
    "agent_id",
    "subagent_type",
    "prompt",
    "code",
    "action",
    "tabID",
    "workdir",
    "cwd",
    "directory",
    "include",
    "glob",
    "what",
    "task_id",
    "summary",
    "outcome",
    "ready",
    "delivery",
];

fn extract_first_patch_header_line(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("*** ") {
            let lower = rest.trim_start().to_ascii_lowercase();
            if lower.starts_with("add file:")
                || lower.starts_with("update file:")
                || lower.starts_with("delete file:")
                || lower.starts_with("move file:")
            {
                return Some(truncate_chars(line.trim_end(), MAX_HEADER_FIELD_CHARS));
            }
        }
    }
    None
}

fn compact_input_map(map: &Map<String, Value>, depth: usize) -> Map<String, Value> {
    let mut out = Map::new();
    for &key in TARGET_INPUT_KEYS {
        let Some(val) = map.get(key) else {
            continue;
        };
        match val {
            Value::String(s) => {
                let text = if matches!(key, "prompt" | "code" | "command" | "CommandLine" | "cmd") {
                    first_line(s)
                } else {
                    s.as_str()
                };
                out.insert(
                    key.to_owned(),
                    Value::String(truncate_chars(text, MAX_HEADER_FIELD_CHARS)),
                );
            }
            Value::Number(_) | Value::Bool(_) => {
                out.insert(key.to_owned(), val.clone());
            }
            Value::Array(arr) if key == "command" => {
                let joined = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ");
                if !joined.is_empty() {
                    out.insert(
                        key.to_owned(),
                        Value::String(truncate_chars(first_line(&joined), MAX_HEADER_FIELD_CHARS)),
                    );
                }
            }
            _ => {}
        }
    }
    if let Some(Value::Array(paths)) = map.get("paths") {
        if let Some(first) = paths.first().and_then(Value::as_str) {
            out.insert(
                "paths".to_owned(),
                Value::Array(vec![Value::String(truncate_chars(
                    first,
                    MAX_HEADER_FIELD_CHARS,
                ))]),
            );
        }
    }
    if !out.contains_key("path") && !out.contains_key("filePath") && !out.contains_key("file_path")
    {
        for patch_key in ["patchText", "patch_text", "patch"] {
            if let Some(patch_str) = map.get(patch_key).and_then(Value::as_str) {
                if let Some(header) = extract_first_patch_header_line(patch_str) {
                    out.insert(patch_key.to_owned(), Value::String(header));
                    break;
                }
            }
        }
    }
    if depth < 2 {
        if let Some(Value::Object(args)) = map.get("arguments") {
            let nested = compact_input_map(args, depth + 1);
            if !nested.is_empty() {
                out.insert("arguments".to_owned(), Value::Object(nested));
            }
        }
    }
    out
}

fn compact_metadata(meta: &Value) -> Option<Value> {
    let map = meta.as_object()?;
    let mut out = Map::new();
    for key in [
        "status",
        "exit",
        "exitCode",
        "exit_code",
        "timedOut",
        "timeout",
        "isError",
        "is_error",
        "sessionID",
        "sessionId",
        "session_id",
        "truncated",
    ] {
        if let Some(val) = map.get(key) {
            match val {
                Value::Bool(_) | Value::Number(_) => {
                    out.insert(key.to_owned(), val.clone());
                }
                Value::String(s) => {
                    out.insert(
                        key.to_owned(),
                        Value::String(truncate_chars(first_line(s), MAX_HEADER_FIELD_CHARS)),
                    );
                }
                _ => {}
            }
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// Produce the compact ~400-byte header representation of the newest activity
/// item for [`ToolGroup::latest`].
pub fn compact_header_item(item: &TimelineItem) -> TimelineItem {
    let part = match &item.part {
        AgentPart::Tool(call) => {
            let input = match &call.input {
                Value::Object(map) => Value::Object(compact_input_map(map, 0)),
                Value::String(s) => {
                    Value::String(truncate_chars(first_line(s), MAX_HEADER_FIELD_CHARS))
                }
                _ => Value::Object(Map::new()),
            };
            AgentPart::Tool(ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                title: call
                    .title
                    .as_deref()
                    .map(|t| truncate_chars(first_line(t), MAX_HEADER_FIELD_CHARS)),
                input,
                output: None,
                content: None,
                metadata: call.metadata.as_ref().and_then(compact_metadata),
                state: call.state,
                status: call.status,
                error: call.error.as_ref().map(|e| AgentErrorInfo {
                    name: truncate_chars(&e.name, 128),
                    message: truncate_chars(first_line(&e.message), MAX_HEADER_FIELD_CHARS),
                    status: e.status,
                    retry_after_ms: e.retry_after_ms,
                }),
                child_session_id: call.child_session_id.clone(),
                background: call.background,
                input_partial: call
                    .input_partial
                    .as_deref()
                    .map(|p| truncate_chars(first_line(p), MAX_HEADER_FIELD_CHARS)),
                truncated: call.truncated,
                time: call.time,
            })
        }
        AgentPart::Reasoning { text, duration_ms } => {
            let line = text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("");
            AgentPart::Reasoning {
                text: truncate_chars(line, MAX_HEADER_FIELD_CHARS),
                duration_ms: *duration_ms,
            }
        }
        AgentPart::Shell {
            shell_id,
            command,
            status,
            exit,
            truncated,
            ..
        } => AgentPart::Shell {
            shell_id: shell_id.clone(),
            command: truncate_chars(first_line(command), MAX_HEADER_FIELD_CHARS),
            status: status.clone(),
            exit: *exit,
            output: None,
            truncated: *truncated,
        },
        AgentPart::Diff { file, .. } => AgentPart::Diff {
            file: truncate_chars(file, MAX_HEADER_FIELD_CHARS),
            diff: String::new(),
        },
        AgentPart::Todo { .. } => AgentPart::Todo { items: Vec::new() },
        other => other.clone(),
    };
    TimelineItem {
        id: item.id.clone(),
        message_id: item.message_id.clone(),
        role: item.role,
        part,
        seq: item.seq,
        updated_ms: item.updated_ms,
        ordinal: item.ordinal,
        attachments: None,
        image_assets: None,
        generation: None,
        origin: None,
    }
}

fn surfaced_items(
    visible_run: &[&TimelineItem],
    permissions: &[PermissionRequest],
    is_tail: bool,
) -> Vec<TimelineItem> {
    if permissions.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<TimelineItem> = visible_run
        .iter()
        .filter(|item| match &item.part {
            AgentPart::Tool(call) => permissions.iter().any(|perm| {
                perm.source_tool_call_id
                    .as_deref()
                    .is_some_and(|id| id == call.id || id == item.id)
            }),
            _ => false,
        })
        .map(|item| (*item).clone())
        .collect();
    if out.is_empty() && is_tail && permissions.iter().any(|p| p.source_tool_call_id.is_none()) {
        if let Some(running) = visible_run.iter().rev().find(|i| is_activity_running(i)) {
            out.push((*running).clone());
        }
    }
    out
}

/// Build an authoritative [`AgentPart::ToolGroup`] wrapper [`TimelineItem`] for
/// a contiguous run of raw timeline items. Returns `None` if `run` holds zero
/// visible [`TimelineDisplayClass::Activity`] items.
pub fn build_tool_group(
    run: &[TimelineItem],
    permissions: &[PermissionRequest],
    is_tail: bool,
) -> Option<TimelineItem> {
    let visible: Vec<&TimelineItem> = run
        .iter()
        .filter(|item| display_class(item) == TimelineDisplayClass::Activity)
        .collect();
    build_tool_group_from_refs(&visible, permissions, is_tail)
}

pub fn build_tool_group_from_refs(
    visible: &[&TimelineItem],
    permissions: &[PermissionRequest],
    is_tail: bool,
) -> Option<TimelineItem> {
    let first = *visible.first()?;
    let last = *visible.last()?;

    let mut calls = 0u32;
    let mut thoughts = 0u32;
    let mut failed = 0u32;
    let mut first_failed_id: Option<String> = None;
    let mut running = false;
    let mut added = 0u32;
    let mut removed = 0u32;
    let mut span: Option<(u64, u64)> = None;
    let mut max_seq = first.seq;
    let mut max_updated_ms = first.updated_ms;

    for &item in visible {
        max_seq = max_seq.max(item.seq);
        max_updated_ms = max_updated_ms.max(item.updated_ms);
        if matches!(item.part, AgentPart::Reasoning { .. }) {
            thoughts = thoughts.saturating_add(1);
        } else {
            calls = calls.saturating_add(1);
        }
        if is_activity_failed(item) {
            failed = failed.saturating_add(1);
            if first_failed_id.is_none() {
                first_failed_id = Some(item.id.clone());
            }
        }
        if is_activity_running(item) {
            running = true;
        }
        let (item_add, item_rem) = activity_diff_counts(item);
        added = added.saturating_add(item_add);
        removed = removed.saturating_add(item_rem);

        if let AgentPart::Tool(call) = &item.part {
            let start = call.time.ran.or(call.time.created);
            if let (Some(s), Some(c)) = (start, call.time.completed) {
                if c >= s {
                    span = Some(match span {
                        Some((min_s, max_c)) => (min_s.min(s), max_c.max(c)),
                        None => (s, c),
                    });
                }
            }
        }
    }

    let item_count = calls.saturating_add(thoughts);
    let duration_ms = if running {
        None
    } else {
        span.map(|(start, end)| end.saturating_sub(start))
    };
    let latest_failed = is_activity_failed(last);
    let latest = Some(Box::new(compact_header_item(last)));
    let single_item = (item_count == 1 && item_wire_bytes(first) <= MAX_SINGLE_ITEM_WIRE_BYTES)
        .then(|| Box::new(first.clone()));
    let surfaced = surfaced_items(visible, permissions, is_tail);
    let group_id = tool_group_id(&first.id);

    Some(TimelineItem {
        id: group_id.clone(),
        message_id: first.message_id.clone(),
        role: TimelineRole::Assistant,
        part: AgentPart::ToolGroup(ToolGroup {
            group_id,
            first_item_id: first.id.clone(),
            last_item_id: last.id.clone(),
            sort_rank: kind_rank(&first.part),
            calls,
            thoughts,
            item_count,
            failed,
            first_failed_id,
            latest_failed,
            running,
            added,
            removed,
            duration_ms,
            latest,
            single_item,
            surfaced,
        }),
        seq: max_seq,
        updated_ms: max_updated_ms,
        ordinal: first.ordinal,
        attachments: None,
        image_assets: None,
        generation: None,
        origin: None,
    })
}

/// Collapse an ordered timeline slice into visible blocks (`Standalone` items +
/// `AgentPart::ToolGroup` items), dropping `Invisible` items.
pub fn group_timeline_items<'a>(
    items: impl IntoIterator<Item = &'a TimelineItem>,
    permissions: &[PermissionRequest],
) -> Vec<TimelineItem> {
    let raw: Vec<&TimelineItem> = items.into_iter().collect();
    let last_standalone_idx = raw
        .iter()
        .rposition(|item| display_class(item) == TimelineDisplayClass::Standalone);

    let mut out = Vec::new();
    let mut run: Vec<&TimelineItem> = Vec::new();
    for (idx, &item) in raw.iter().enumerate() {
        match display_class(item) {
            TimelineDisplayClass::Invisible => {}
            TimelineDisplayClass::Activity => {
                run.push(item);
            }
            TimelineDisplayClass::Standalone => {
                if !run.is_empty() {
                    if let Some(group) = build_tool_group_from_refs(&run, permissions, false) {
                        out.push(group);
                    }
                    run.clear();
                }
                let _ = idx;
                out.push(item.clone());
            }
        }
    }
    if !run.is_empty() {
        let is_tail = last_standalone_idx.is_none_or(|last_st| {
            raw.iter()
                .rposition(|item| std::ptr::eq(*item, *run.last().unwrap()))
                .is_some_and(|run_end| run_end > last_st)
        });
        if let Some(group) = build_tool_group_from_refs(&run, permissions, is_tail) {
            out.push(group);
        }
    }
    out
}

/// Raw anchor ID for a timeline block (`first_item_id` when `item` is a
/// `ToolGroup`, otherwise `item.id`).
pub fn raw_anchor_id(item: &TimelineItem) -> &str {
    match &item.part {
        AgentPart::ToolGroup(group) => group.first_item_id.as_str(),
        _ => item.id.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::domain::{MessageImageAsset, ToolTime};
    use serde_json::json;

    fn text_item(
        id: &str,
        msg_id: &str,
        role: TimelineRole,
        ordinal: u64,
        text: &str,
    ) -> TimelineItem {
        TimelineItem {
            id: id.into(),
            message_id: msg_id.into(),
            role,
            part: AgentPart::Text { text: text.into() },
            seq: 1,
            updated_ms: 100,
            ordinal,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    fn reasoning_item(id: &str, msg_id: &str, ordinal: u64, text: &str) -> TimelineItem {
        TimelineItem {
            id: id.into(),
            message_id: msg_id.into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Reasoning {
                text: text.into(),
                duration_ms: Some(250),
            },
            seq: 2,
            updated_ms: 200,
            ordinal,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    fn tool_item(id: &str, msg_id: &str, ordinal: u64, seq: u64, call: ToolCall) -> TimelineItem {
        TimelineItem {
            id: id.into(),
            message_id: msg_id.into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Tool(call),
            seq,
            updated_ms: 300 + seq,
            ordinal,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    #[test]
    fn tool_group_wire_shape_sort_rank_and_summary_metrics_match_contract() {
        let r0 = reasoning_item(
            "m1:r0",
            "m1",
            0,
            "\n\n  First line of deep reasoning that exceeds normal width  \nSecond line",
        );
        let edit_call = ToolCall {
            id: "c1".into(),
            name: "edit_file".into(),
            title: Some("Edit lib.rs".into()),
            input: json!({
                "file_path": "/repo/src/lib.rs",
                "oldString": "a\nb\n",
                "newString": "a\nc\nd\ne\n",
                "huge_blob": "x".repeat(40_000),
            }),
            output: Some(json!("y".repeat(40_000))),
            content: Some(json!([{"type": "text", "text": "y".repeat(40_000)}])),
            metadata: Some(json!({
                "files": [{"file": "src/lib.rs", "additions": 3, "deletions": 1, "patch": "z".repeat(20_000)}]
            })),
            state: ToolCallStatus::Completed,
            status: ToolCallStatus::Completed,
            error: None,
            child_session_id: None,
            background: false,
            input_partial: None,
            truncated: false,
            time: ToolTime {
                created: Some(1_000),
                ran: Some(1_100),
                completed: Some(1_500),
            },
        };
        let t1 = tool_item("m1:tool:c1", "m1", 1, 3, edit_call);

        let failed_shell = ToolCall {
            id: "c2".into(),
            name: "bash".into(),
            title: None,
            input: json!({
                "command": format!("{}\necho second", "cargo test --locked ".repeat(20)),
                "unlisted": "secret-large-payload".repeat(100),
            }),
            output: Some(json!("test failed\nCommand exited with code 101")),
            content: None,
            metadata: Some(json!({"exit": 101, "huge": "z".repeat(10_000)})),
            state: ToolCallStatus::Completed,
            status: ToolCallStatus::Completed,
            error: None,
            child_session_id: None,
            background: false,
            input_partial: None,
            truncated: false,
            time: ToolTime {
                created: Some(1_500),
                ran: Some(1_600),
                completed: Some(4_100),
            },
        };
        let mut t2 = tool_item("m1:tool:c2", "m1", 2, 4, failed_shell);
        t2.image_assets = Some(vec![MessageImageAsset::unavailable("x.png", "missing")]);

        let answer = text_item("m1:t0", "m1", TimelineRole::Assistant, 0, "Fixed it.");

        let perm = PermissionRequest {
            id: "perm-1".into(),
            asid: crate::agents::domain::AgentSessionId("s1".into()),
            action: "execute".into(),
            resources: vec![],
            save: vec![],
            prompt: "Allow?".into(),
            tool: Some("bash".into()),
            source_message_id: Some("m1".into()),
            source_tool_call_id: Some("c1".into()),
            metadata: None,
            message: None,
            options: vec![],
        };

        let mut raw = [r0.clone(), t1.clone(), t2.clone(), answer.clone()];
        raw.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        // At ordinal 0, Reasoning (rank 0) sorts strictly before Assistant Text (rank 1).
        // Wait: t1/t2 have ordinal 1 and 2, so in `raw` order is r0 (ord 0, rank 0), answer (ord 0, rank 1), t1 (ord 1), t2 (ord 2).
        // Test contiguous run [r0, t1, t2] before an ordinal-3 answer:
        let mut answer_after = answer;
        answer_after.ordinal = 3;
        let grouped = group_timeline_items(&[r0, t1, t2, answer_after.clone()], &[perm]);
        assert_eq!(grouped.len(), 2);

        let grp_item = &grouped[0];
        assert_eq!(grp_item.id, "grp_m1:r0");
        assert_eq!(grp_item.message_id, "m1");
        assert_eq!(grp_item.ordinal, 0);
        assert_eq!(grp_item.seq, 4);
        // Even if answer shared ordinal 0 (streaming), sort_rank=0 keeps grp_m1:r0 before Text (rank 1)!
        let streaming_answer = text_item("m1:t0", "m1", TimelineRole::Assistant, 0, "Streaming");
        assert!(grp_item.sort_key() < streaming_answer.sort_key());

        let AgentPart::ToolGroup(ref tg) = grp_item.part else {
            panic!("expected ToolGroup");
        };
        assert_eq!(tg.group_id, "grp_m1:r0");
        assert_eq!(tg.first_item_id, "m1:r0");
        assert_eq!(tg.last_item_id, "m1:tool:c2");
        assert_eq!(tg.sort_rank, 0);
        assert_eq!(tg.thoughts, 1);
        assert_eq!(tg.calls, 2);
        assert_eq!(tg.item_count, 3);
        assert_eq!(tg.failed, 1);
        assert_eq!(tg.first_failed_id.as_deref(), Some("m1:tool:c2"));
        assert!(tg.latest_failed);
        assert!(!tg.running);
        assert_eq!(tg.added, 3);
        assert_eq!(tg.removed, 1);
        assert_eq!(tg.duration_ms, Some(4_100 - 1_100));
        assert!(tg.single_item.is_none());
        assert_eq!(tg.surfaced.len(), 1);
        assert_eq!(tg.surfaced[0].id, "m1:tool:c1");

        let latest = tg.latest.as_ref().expect("latest header item");
        assert!(latest.image_assets.is_none());
        let AgentPart::Tool(ref latest_call) = latest.part else {
            panic!("expected compacted tool");
        };
        assert!(latest_call.output.is_none());
        assert!(latest_call.content.is_none());
        let cmd = latest_call.input["command"].as_str().unwrap();
        assert!(cmd.chars().count() <= 256);
        assert!(!cmd.contains('\n'));
        assert!(latest_call.input.get("unlisted").is_none());
        assert!(latest_call.metadata.as_ref().unwrap().get("huge").is_none());

        let wire = serde_json::to_value(grp_item).unwrap();
        assert_eq!(wire["part"]["type"], "tool_group");
        assert_eq!(wire["part"]["group_id"], "grp_m1:r0");
        assert_eq!(wire["part"]["calls"], 2);
        assert_eq!(wire["part"]["thoughts"], 1);
        assert_eq!(wire["part"]["item_count"], 3);
    }

    #[test]
    fn single_item_is_embedded_only_when_within_16k_wire_budget() {
        let small_call = ToolCall {
            id: "c-small".into(),
            name: "read_file".into(),
            title: Some("Read Cargo.toml".into()),
            input: json!({"path": "Cargo.toml"}),
            output: Some(json!("[package]\nname = \"demo\"")),
            content: None,
            metadata: None,
            state: ToolCallStatus::Completed,
            status: ToolCallStatus::Completed,
            error: None,
            child_session_id: None,
            background: false,
            input_partial: None,
            truncated: false,
            time: ToolTime::default(),
        };
        let small = tool_item("m1:tool:c-small", "m1", 0, 1, small_call.clone());
        let grp_small = build_tool_group(std::slice::from_ref(&small), &[], true).unwrap();
        let AgentPart::ToolGroup(tg_small) = grp_small.part else {
            panic!("expected ToolGroup");
        };
        assert_eq!(tg_small.item_count, 1);
        assert_eq!(tg_small.single_item.as_deref(), Some(&small));

        let mut huge_call = small_call;
        huge_call.output = Some(json!("x".repeat(20 * 1024)));
        let huge = tool_item("m2:tool:c-huge", "m2", 0, 2, huge_call);
        let grp_huge = build_tool_group(std::slice::from_ref(&huge), &[], true).unwrap();
        let serialized = serde_json::to_string(&grp_huge).unwrap();
        assert!(
            serialized.len() < 1024,
            "oversized single-call group must stay compact (<1 KiB), got {} bytes",
            serialized.len()
        );
        let AgentPart::ToolGroup(tg_huge) = grp_huge.part else {
            panic!("expected ToolGroup");
        };
        assert_eq!(tg_huge.item_count, 1);
        assert!(tg_huge.single_item.is_none());
        assert!(tg_huge.latest.is_some());
    }
}
