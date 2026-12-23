//! Fast read-only tail preview of a GitHub Copilot CLI session's local
//! `~/.copilot/session-state/<id>/events.jsonl` transcript without spawning
//! `copilot --acp`.
use std::io::{BufRead, Seek, SeekFrom};
use std::path::Path;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::agents::adapters::acp::recovery::NativeSnapshot;
use crate::agents::domain::TimelineItem;
use crate::agents::ports::agent::AgentError;

const PREVIEW_TAIL_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EVENTS: usize = 50_000;

fn session_events_path(id: &str) -> Option<std::path::PathBuf> {
    if !valid_id(id) {
        return None;
    }
    Some(
        dirs::home_dir()?
            .join(".copilot")
            .join("session-state")
            .join(id)
            .join("events.jsonl"),
    )
}

pub(super) fn transcript_modified(id: &str) -> Option<std::time::SystemTime> {
    std::fs::metadata(session_events_path(id)?)
        .ok()?
        .modified()
        .ok()
}

pub(super) async fn recovery_snapshot(
    id: &str,
    stop: &CancellationToken,
) -> Result<NativeSnapshot, AgentError> {
    let path = session_events_path(id)
        .ok_or_else(|| AgentError::NotAvailable("Copilot session store unavailable".into()))?;
    let id = id.to_owned();
    let stop = stop.clone();
    tokio::task::spawn_blocking(move || snapshot_file(&path, &id, &stop))
        .await
        .map_err(|_| AgentError::NotAvailable("Copilot recovery read interrupted".into()))?
}

fn snapshot_file(
    path: &Path,
    id: &str,
    stop: &CancellationToken,
) -> Result<NativeSnapshot, AgentError> {
    let unavailable = || AgentError::NotAvailable("Copilot session history is incomplete".into());
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| unavailable())?;
    let before = file.metadata().map_err(|_| unavailable())?;
    if !before.is_file() || before.len() > MAX_SNAPSHOT_BYTES {
        return Err(unavailable());
    }
    let mut reader = std::io::BufReader::with_capacity(128 * 1024, &file);
    let mut line = String::new();
    let mut native = NativeSnapshot::empty(id);
    // (user_text, assistant_text, saw_assistant_activity, in_unfinished_turn)
    let mut turn: Option<(String, String, bool, bool)> = None;
    let finish = |native: &mut NativeSnapshot, turn: (String, String, bool, bool)| {
        native
            .entries
            .push(json!({"user": turn.0, "assistant": turn.1}));
        native.last_user = Some(turn.0);
        native.last_assistant = if turn.3 {
            // `assistant.turn_start` without matching `assistant.turn_end`: unsettled.
            None
        } else if !turn.1.is_empty() {
            Some(turn.1)
        } else if turn.2 {
            Some(String::new())
        } else {
            None
        };
    };
    let mut count = 0usize;
    loop {
        if stop.is_cancelled() {
            return Err(unavailable());
        }
        line.clear();
        let read = reader.read_line(&mut line).map_err(|_| unavailable())?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_EVENTS {
            return Err(unavailable());
        }
        let event: Value = serde_json::from_str(trimmed).map_err(|_| unavailable())?;
        match event["type"].as_str() {
            Some("user.message") => {
                if let Some(content) = event["data"]["content"].as_str().filter(|t| !t.is_empty()) {
                    if let Some(done) = turn.take() {
                        finish(&mut native, done);
                    }
                    turn = Some((content.to_owned(), String::new(), false, false));
                }
            }
            Some("assistant.turn_start") => {
                if let Some((_, _, _, in_turn)) = &mut turn {
                    *in_turn = true;
                }
            }
            Some("assistant.turn_end") => {
                if let Some((_, _, _, in_turn)) = &mut turn {
                    *in_turn = false;
                }
            }
            Some("assistant.message") => {
                if let Some((_, answer, saw_assistant, _)) = &mut turn {
                    *saw_assistant = true;
                    if let Some(content) =
                        event["data"]["content"].as_str().filter(|t| !t.is_empty())
                    {
                        answer.clear();
                        answer.push_str(content);
                    }
                }
            }
            Some("tool.execution_start" | "tool.execution_complete") => {
                if let Some((_, _, saw_assistant, _)) = &mut turn {
                    *saw_assistant = true;
                }
            }
            _ => {}
        }
    }
    let after = std::fs::symlink_metadata(path).map_err(|_| unavailable())?;
    if after.len() != before.len() || after.modified().ok() != before.modified().ok() {
        return Err(unavailable());
    }
    if let Some(done) = turn {
        finish(&mut native, done);
    }
    Ok(native)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(super) async fn tail_timeline(
    id: &str,
    limit: usize,
    stop: &CancellationToken,
) -> Result<Vec<TimelineItem>, AgentError> {
    if !valid_id(id) {
        return Ok(Vec::new());
    }
    let Some(root) = dirs::home_dir().map(|home| home.join(".copilot").join("session-state"))
    else {
        return Ok(Vec::new());
    };
    let path = root.join(id).join("events.jsonl");
    let stop = stop.clone();
    tokio::task::spawn_blocking(move || Ok(tail_timeline_file(&path, limit, &stop)))
        .await
        .map_err(|_| AgentError::NotAvailable("Copilot preview read interrupted".into()))?
}

fn tail_timeline_file(path: &Path, limit: usize, stop: &CancellationToken) -> Vec<TimelineItem> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(mut file) = options.open(path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    if !meta.is_file() {
        return Vec::new();
    }
    let len = meta.len();
    let skip_first = len > PREVIEW_TAIL_BYTES;
    if skip_first
        && file
            .seek(SeekFrom::Start(len - PREVIEW_TAIL_BYTES))
            .is_err()
    {
        return Vec::new();
    }
    let mut reader = std::io::BufReader::with_capacity(256 * 1024, &file);
    let mut line = String::new();
    if skip_first {
        let _ = reader.read_line(&mut line);
        line.clear();
    }
    let mut projection = crate::agents::adapters::acp::mapper::Projection::new(false);
    let mut count = 0usize;
    while count < MAX_EVENTS {
        if stop.is_cancelled() {
            break;
        }
        line.clear();
        let Ok(read) = reader.read_line(&mut line) else {
            break;
        };
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        count += 1;
        let Ok(event) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(kind) = event["type"].as_str() else {
            continue;
        };
        let data = &event["data"];
        match kind {
            "user.message" => {
                if let Some(content) = data["content"].as_str().filter(|t| !t.is_empty()) {
                    let _ = projection.update(&json!({
                        "sessionUpdate": "user_message_chunk",
                        "content": { "type": "text", "text": content },
                    }));
                }
            }
            "assistant.message" => {
                let message_id = data["messageId"]
                    .as_str()
                    .or_else(|| event["id"].as_str())
                    .unwrap_or_default();
                if let Some(reasoning) = data["reasoningText"].as_str().filter(|t| !t.is_empty()) {
                    let _ = projection.update(&json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "messageId": message_id,
                        "content": { "type": "text", "text": reasoning },
                    }));
                }
                if let Some(content) = data["content"].as_str().filter(|t| !t.is_empty()) {
                    let _ = projection.update(&json!({
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": message_id,
                        "content": { "type": "text", "text": content },
                    }));
                }
            }
            "tool.execution_start" => {
                if let Some(call_id) = data["toolCallId"].as_str().filter(|s| !s.is_empty()) {
                    let name = data["toolName"].as_str().unwrap_or("tool");
                    let title = data["toolTitle"].as_str().unwrap_or(name);
                    let _ = projection.update(&json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": call_id,
                        "title": title,
                        "name": name,
                        "status": "in_progress",
                        "rawInput": data["arguments"],
                    }));
                }
            }
            "tool.execution_complete" => {
                if let Some(call_id) = data["toolCallId"].as_str().filter(|s| !s.is_empty()) {
                    let status = if data["success"].as_bool() == Some(false) {
                        "failed"
                    } else {
                        "completed"
                    };
                    let _ = projection.update(&json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": call_id,
                        "status": status,
                        "rawOutput": data["result"],
                    }));
                }
            }
            _ => {}
        }
    }
    let mut items = projection.timeline();
    crate::agents::domain::trim_to_newest_blocks(
        &mut items,
        limit,
        crate::agents::adapters::memory_mirror::history_window::MAX_WINDOW_RAW_ROWS,
    );
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::domain::AgentPart;

    #[test]
    fn tail_timeline_parses_copilot_events_jsonl() {
        let dir = crate::test_state_dir().join(format!("copilot-tail-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.jsonl");
        let lines = [
            json!({"type":"session.start","data":{}}),
            json!({"type":"user.message","id":"e1","data":{"content":"hello copilot"}}),
            json!({"type":"tool.execution_start","id":"e2","data":{"toolCallId":"tc1","toolName":"bash","toolTitle":"Running command","arguments":{"command":"ls"}}}),
            json!({"type":"tool.execution_complete","id":"e3","data":{"toolCallId":"tc1","success":true,"result":{"content":"ok"}}}),
            json!({"type":"assistant.message","id":"e4","data":{"messageId":"m1","content":"All done!","reasoningText":"Checked files"}}),
        ];
        let body = lines
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, body).unwrap();

        let items = tail_timeline_file(&path, 50, &CancellationToken::new());
        assert!(items.iter().any(|item| matches!(
            &item.part,
            AgentPart::Text { text } if text.contains("hello copilot")
        )));
        assert!(items.iter().any(|item| matches!(
            &item.part,
            AgentPart::Tool(call) if call.name == "bash"
        )));
        assert!(items.iter().any(|item| matches!(
            &item.part,
            AgentPart::Text { text } if text.contains("All done!")
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_file_tracks_final_turn_prose_tool_only_unanswered_and_in_progress() {
        let dir = crate::test_state_dir().join(format!("copilot-snap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.jsonl");
        let stop = CancellationToken::new();
        let write_events = |events: &[Value]| {
            let body = events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&path, body).unwrap();
        };

        // 1. Multi-turn ending with prose.
        let mut events = vec![
            json!({"type":"user.message","data":{"content":"turn one"}}),
            json!({"type":"assistant.turn_start","data":{"turnId":"t1"}}),
            json!({"type":"assistant.message","data":{"content":"first reply"}}),
            json!({"type":"assistant.turn_end","data":{"turnId":"t1"}}),
        ];
        write_events(&events);
        let snap1 = snapshot_file(&path, "c1", &stop).unwrap();
        assert_eq!(snap1.entries.len(), 1);
        assert_eq!(snap1.last_user.as_deref(), Some("turn one"));
        assert_eq!(snap1.last_assistant.as_deref(), Some("first reply"));

        // 2. Second user turn unanswered on disk: must NOT inherit Turn 1's prose.
        events.push(json!({"type":"user.message","data":{"content":"turn two"}}));
        write_events(&events);
        let snap2 = snapshot_file(&path, "c1", &stop).unwrap();
        assert_eq!(snap2.last_user.as_deref(), Some("turn two"));
        assert_eq!(snap2.last_assistant, None);

        // 3. Second turn still in flight (`turn_start` without `turn_end`): unsettled (`None`).
        events.push(json!({"type":"assistant.turn_start","data":{"turnId":"t2"}}));
        events.push(
            json!({"type":"tool.execution_complete","data":{"toolCallId":"tc2","success":true}}),
        );
        write_events(&events);
        let snap3 = snapshot_file(&path, "c1", &stop).unwrap();
        assert_eq!(snap3.last_assistant, None);

        // 4. Second turn ends (`turn_end`) with tool calls only (`""` prose): `Some("")`.
        events.push(json!({"type":"assistant.turn_end","data":{"turnId":"t2"}}));
        write_events(&events);
        let snap4 = snapshot_file(&path, "c1", &stop).unwrap();
        assert_eq!(snap4.entries.len(), 2);
        assert_eq!(snap4.last_user.as_deref(), Some("turn two"));
        assert_eq!(snap4.last_assistant.as_deref(), Some(""));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
