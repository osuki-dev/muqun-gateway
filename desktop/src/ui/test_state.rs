//! Starting states for view tests: three sessions on this computer, the
//! first one open with a short conversation.

use muqun_gateway::agents::{
    AgentPart, AgentSessionInfo, AgentSessionStatus, TimelineItem, TimelineRole,
};
use muqun_gateway::platform::discovery::AgentDiscoveryInfo;
use rune::TextEdit;
use serde_json::json;

use super::{Mode, SessionSlot, Tile, UiState};

const PATCH: &str = "diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 pub fn greet(name: &str) -> String {
-    format!(\"hi {name}\")
+    let name = name.trim();
+    format!(\"Hello, {name}!\")
 }
";

fn info(asid: &str, agent: &str, status: &str, dir: &str, age: u64) -> AgentSessionInfo {
    serde_json::from_value(json!({
        "asid": asid, "agent_id": agent, "title": format!("Session {asid}"), "status": status,
        "directory": dir, "updated_ms": super::now_ms() - age,
        "model": { "provider_id": "provider", "model_id": "model-large", "variant": "medium" },
    }))
    .expect("session")
}

/// An agent that supports none of the optional features.
fn agent(id: &str, name: &str, enabled: bool) -> AgentDiscoveryInfo {
    let features: serde_json::Map<_, _> = [
        "streaming",
        "reasoningEffort",
        "modelSelection",
        "toolApprovals",
        "worktrees",
        "revert",
        "stagedRevert",
        "inbox",
        "modes",
        "skills",
        "slashCommands",
        "compaction",
        "backgroundShells",
        "attachments",
        "attachmentsByPath",
    ]
    .iter()
    .map(|k| (k.to_string(), json!(false)))
    .collect();
    serde_json::from_value(json!({
        "id": id, "name": name, "kind": id,
        "status": if enabled { "connected" } else { "disabled" },
        "enabled": enabled, "models": [], "modes": [], "features": features,
    }))
    .expect("agent")
}

fn item(id: &str, role: TimelineRole, part: AgentPart) -> TimelineItem {
    TimelineItem {
        id: id.into(),
        message_id: format!("m-{id}"),
        role,
        part,
        seq: 0,
        updated_ms: 0,
        ordinal: 0,
        attachments: None,
        image_assets: None,
        generation: None,
        origin: None,
    }
}

fn text(id: &str, role: TimelineRole, text: &str) -> TimelineItem {
    item(id, role, AgentPart::Text { text: text.into() })
}

fn tool(id: &str, name: &str, state: &str, call: serde_json::Value) -> TimelineItem {
    let mut value = json!({ "id": id, "name": name, "input": {}, "state": state, "status": state });
    if let (Some(base), Some(extra)) = (value.as_object_mut(), call.as_object()) {
        base.extend(extra.clone());
    }
    let call = serde_json::from_value(value).expect("tool call");
    item(id, TimelineRole::Assistant, AgentPart::Tool(call))
}

/// Three sessions (`s1` busy and selected), two enabled agents, past the
/// welcome and the splash.
fn base(s: &mut UiState) {
    s.hub_label = "local gateway".into();
    s.agents_seen = true;
    s.splash = None;
    s.cfg.general.welcomed = true;
    s.agents = vec![
        agent("alpha", "Alpha", true),
        agent("beta", "Beta", true),
        agent("gamma", "Gamma", false),
    ];
    s.start_agent = "alpha".into();
    s.start_cwd = TextEdit::new("/home/user/project");
    s.sessions = vec![
        info("s1", "alpha", "busy", "/home/user/project", 1_000),
        info("s2", "beta", "idle", "/home/user/project", 60_000),
        info("s3", "alpha", "idle", "/home/user/other", 3_600_000),
    ];
    s.selected = Some("s1".into());
}

/// Open `s1` with `items` as its whole history.
fn open(s: &mut UiState, items: Vec<TimelineItem>) {
    s.open_session_current("s1");
    s.apply_updates(vec![crate::model::inbox::Update::Snapshot(Box::new(
        muqun_gateway::agents::ports::AgentSessionSnapshot {
            info: s.sessions[0].clone(),
            timeline: items,
            permissions: vec![],
            forms: vec![],
            inbox: vec![],
            seq: 1,
        },
    ))]);
    s.mode = Mode::Session;
}

fn conversation() -> Vec<TimelineItem> {
    use TimelineRole::{Assistant, User};
    vec![
        text("u1", User, "Make `greet` trim its argument."),
        item(
            "r1",
            Assistant,
            AgentPart::Reasoning {
                text: "Trim first.".into(),
                duration_ms: Some(2300),
            },
        ),
        text("a1", Assistant, "I'll update `greet` and run the tests."),
        tool(
            "t1",
            "edit",
            "completed",
            json!({
                "title": "Edit src/lib.rs", "input": { "file_path": "src/lib.rs" },
                "output": "Applied 1 edit.",
                "metadata": { "files": [{ "file": "src/lib.rs", "patch": PATCH }] },
            }),
        ),
    ]
}

/// Home with a typed first prompt; nothing selected.
pub(crate) fn home(s: &mut UiState) {
    base(s);
    s.selected = None;
    s.mode = Mode::Home;
    s.start_draft = TextEdit::new("Add a settings page.");
}

/// `s1` open with its conversation, the right panel open.
pub(crate) fn session(s: &mut UiState) {
    base(s);
    open(s, conversation());
    s.right_open = true;
    s.right.set_open(true);
}

/// `s1` (focused) and `s2` side by side; `s2`'s reply starts with "Reading".
pub(crate) fn split(s: &mut UiState) {
    base(s);
    open(s, conversation());
    s.tiles = vec![
        Tile::session("s1"),
        Tile {
            slot: SessionSlot {
                draft: TextEdit::new("Also check the wording"),
                ..SessionSlot::default()
            },
            ..Tile::session("s2")
        },
    ];
    let mut parked = super::timeline::SessionTimeline::default();
    parked.replace(vec![
        text("s2-u1", TimelineRole::User, "Review the release notes."),
        text(
            "s2-a1",
            TimelineRole::Assistant,
            "Reading the notes now.\n\n- One entry repeats its number.",
        ),
    ]);
    parked.earlier_exhausted = true;
    s.timelines.insert("s2".into(), parked);
    s.focus = 0;
}

/// `s1` finished a turn whose calls fold into group `grp-g1-r1`; call
/// `g1-8` in it failed.
pub(crate) fn tool_groups(s: &mut UiState) {
    use TimelineRole::{Assistant, User};
    base(s);
    s.sessions[0].status = AgentSessionStatus::Idle;
    let read = |id: &str, path: &str| {
        tool(
            id,
            "Read",
            "completed",
            json!({ "input": { "file_path": path }, "output": "fn main() {}" }),
        )
    };
    let sh = |id: &str, cmd: &str, out: &str, exit: i64| {
        tool(
            id,
            "Bash",
            if exit == 0 { "completed" } else { "failed" },
            json!({ "input": { "command": cmd }, "output": out, "metadata": { "exit": exit } }),
        )
    };
    open(
        s,
        vec![
            text("u1", User, "Pressing Pay twice charges twice. Fix it."),
            text("a1", Assistant, "Tracing the handler."),
            item(
                "g1-r1",
                Assistant,
                AgentPart::Reasoning {
                    text: "Nothing guards a second press.".into(),
                    duration_ms: Some(2400),
                },
            ),
            read("g1-1", "src/pay.ts"),
            read("g1-2", "src/api.ts"),
            sh("g1-8", "npm test", "1 failed", 1),
            sh("g1-9", "npm test", "4 passed", 0),
            text(
                "a2",
                Assistant,
                "Fixed: the handler now ignores a second press.",
            ),
        ],
    );
    if let Some(tl) = s.timelines.get_mut("s1") {
        tl.earlier_exhausted = true;
    }
    s.right_open = false;
    s.right.set_open(false);
}
