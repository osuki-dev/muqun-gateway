use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::driver::NOT_SIGNED_IN;
use super::{store, AntigravityDriver};
use crate::agents::adapters::memory_mirror::MemoryMirror;
use crate::agents::domain::{AgentSessionStatus, ModelRef};
use crate::agents::ports::agent::{AgentError, AgentPort};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn scratch() -> Scratch {
    let path = std::env::temp_dir().join(format!("muqun-antigravity-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(path.join("conversations")).unwrap();
    Scratch(path)
}

#[test]
fn listing_reads_top_level_conversations_with_folders_newest_first() {
    let root = scratch();
    let db = rusqlite::Connection::open(root.0.join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text NOT NULL DEFAULT '',
           preview text NOT NULL DEFAULT '', step_count integer NOT NULL DEFAULT 0,
           last_modified_time datetime NOT NULL, workspace_uris text NOT NULL,
           parent_conversation_id text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0,
           last_user_input_time datetime NOT NULL);",
    )
    .unwrap();
    let never = "0001-01-01 00:00:00+00:00";
    // (id, title, preview, steps, modified, user input, folders, parent, depth)
    for row in [
        (
            "a-titled",
            "Fix the build",
            "",
            4,
            "2026-10-30 08:00:00.5+00:00",
            never,
            r#"["file:///work/app"]"#,
            "",
            0,
        ),
        (
            "b-untitled",
            "",
            "Reply with PONG",
            2,
            never,
            "2026-10-31 09:00:00+00:00",
            r#"["file:///work/my%20app"]"#,
            "",
            0,
        ),
        (
            "c-subagent",
            "Child",
            "",
            3,
            "2026-10-31 10:00:00+00:00",
            never,
            r#"["file:///work/app"]"#,
            "a-titled",
            1,
        ),
        (
            "d-empty",
            "",
            "",
            0,
            "2026-10-31 10:00:00+00:00",
            never,
            r#"["file:///work/app"]"#,
            "",
            0,
        ),
        (
            "e-nofolder",
            "No folder",
            "",
            2,
            "2026-10-31 10:00:00+00:00",
            never,
            "",
            "",
            0,
        ),
        (
            "f-undated",
            "Undated",
            "",
            1,
            never,
            never,
            r#"["file:///work/app"]"#,
            "",
            0,
        ),
    ] {
        db.execute(
            "INSERT INTO conversation_summaries VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![row.0, row.1, row.2, row.3, row.4, row.6, row.7, row.8, row.5],
        )
        .unwrap();
    }
    drop(db);
    let stop = CancellationToken::new();
    assert_eq!(
        store::list_at(&root.0, None, &stop).unwrap(),
        [
            json!({"sessionId":"b-untitled","cwd":"/work/my app","title":"Reply with PONG","updatedAt":"2026-10-31T09:00:00.000Z"}),
            json!({"sessionId":"a-titled","cwd":"/work/app","title":"Fix the build","updatedAt":"2026-10-30T08:00:00.500Z"}),
            json!({"sessionId":"f-undated","cwd":"/work/app","title":"Undated"}),
        ]
    );
    let scoped = store::list_at(&root.0, Some("/work/app"), &stop).unwrap();
    assert_eq!(scoped.len(), 2);
    let absent = Path::new("/nonexistent-muqun-antigravity");
    assert!(store::list_at(absent, None, &stop).unwrap().is_empty());
}

#[test]
fn listing_excludes_other_antigravity_apps_and_missing_step_files() {
    let base = scratch();
    let cli_root = base.0.join("antigravity-cli");
    std::fs::create_dir_all(cli_root.join("conversations")).unwrap();
    std::fs::write(
        cli_root.join("conversations").join("cli-live.db"),
        b"sqlite",
    )
    .unwrap();

    let db = rusqlite::Connection::open(cli_root.join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries (
           conversation_id text PRIMARY KEY,
           title text NOT NULL DEFAULT '',
           preview text NOT NULL DEFAULT '',
           step_count integer NOT NULL DEFAULT 0,
           last_modified_time datetime NOT NULL,
           workspace_uris text NOT NULL,
           parent_conversation_id text NOT NULL DEFAULT '',
           nesting_depth integer NOT NULL DEFAULT 0,
           last_user_input_time datetime NOT NULL,
           app_data_dir text NOT NULL DEFAULT ''
         );",
    )
    .unwrap();
    let ts = "2026-12-22 10:00:00+00:00";
    for (id, title, app_dir) in [
        ("cli-live", "CLI session on disk", "antigravity-cli"),
        ("cli-orphan", "Deleted trajectory", "antigravity-cli"),
        ("desktop-ide", "Google Drive session", "antigravity"),
    ] {
        db.execute(
            "INSERT INTO conversation_summaries VALUES (?1,?2,'',3,?3,'[\"file:///work/seafun\"]','',0,?3,?4)",
            rusqlite::params![id, title, ts, app_dir],
        )
        .unwrap();
    }
    drop(db);

    let stop = CancellationToken::new();
    let listed = store::list_at(&cli_root, None, &stop).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["sessionId"], "cli-live");

    assert_eq!(
        super::driver::safe_error_message(
            &json!({"code": -32002, "message": "Resource not found"})
        ),
        Some(super::driver::CONVERSATION_UNAVAILABLE),
    );
}

/// A length-delimited protobuf field; keys and lengths here fit two bytes.
fn field(number: u64, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for mut value in [number << 3 | 2, bytes.len() as u64] {
        while value >= 0x80 {
            out.push((value as u8) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }
    out.extend_from_slice(bytes);
    out
}

#[test]
fn recovery_evidence_is_one_entry_per_user_turn_with_the_last_reply() {
    let root = scratch();
    let db = rusqlite::Connection::open(root.0.join("conversations").join("conv-1.db")).unwrap();
    db.execute_batch("CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer NOT NULL, step_payload blob);")
        .unwrap();
    // A varint field ahead of the text checks that other fields are skipped.
    let user = |text: &str| [vec![0x08, 0x0e], field(19, &field(2, text.as_bytes()))].concat();
    let reply = |text: &str| field(20, &field(1, text.as_bytes()));
    for (idx, kind, payload) in [
        (0, 7, b"setup".to_vec()),
        (1, 14, user("first")),
        (2, 15, reply("one")),
        (3, 14, user("second")),
        (4, 21, b"tool".to_vec()),
        (5, 15, reply("")),
        (6, 15, reply("two")),
    ] {
        db.execute(
            "INSERT INTO steps VALUES (?1,?2,?3)",
            rusqlite::params![idx, kind, payload],
        )
        .unwrap();
    }
    drop(db);
    let stop = CancellationToken::new();
    let snapshot = store::snapshot_at(&root.0, "conv-1", &stop).unwrap();
    assert_eq!(snapshot.session_id, "conv-1");
    assert_eq!(
        snapshot.entries,
        [
            json!({"user":"first","replies":["one"],"steps":[14,15]}),
            json!({"user":"second","replies":["two"],"steps":[14,21,15,15]}),
        ]
    );
    assert_eq!(snapshot.last_user.as_deref(), Some("second"));
    assert_eq!(snapshot.last_assistant.as_deref(), Some("two"));
    assert!(store::snapshot_at(&root.0, "missing", &stop).is_err());
}

const FAKE_AGY: &str = r#"#!/usr/bin/env python3
import json, os, sys
if sys.argv[1:3] == ['conversations', 'clean']:
    args = [a for a in sys.argv[3:] if a not in ('--yes', '-y', '--')]
    cid = args[0] if args else ''
    with open(os.path.join(os.path.dirname(sys.argv[0]), 'cleaned.jsonl'), 'a') as f:
        f.write(json.dumps({'id': cid}) + '\n')
    if cid == 'missing-saved':
        sys.stderr.write(f'Error: conversation "{cid}" not found\n')
        sys.exit(1)
    sys.exit(0)
def send(v): print(json.dumps(v), flush=True)
def log(v):
    with open('requests.jsonl', 'a') as f: f.write(json.dumps(v) + '\n')
config = {'models': {'availableModels': [{'modelId': 'flash-high', 'name': 'Flash (High)'}], 'currentModelId': 'flash-high'},
          'configOptions': [{'id': 'model', 'category': 'model', 'type': 'select', 'currentValue': 'flash', 'options': [{'value': 'flash', 'name': 'Flash'}]},
                            {'id': 'thought_level', 'category': 'thought_level', 'type': 'select', 'currentValue': 'high', 'options': [{'value': 'low', 'name': 'Low'}, {'value': 'high', 'name': 'High'}]}]}
authenticated = False
for line in sys.stdin:
    m = json.loads(line); method = m.get('method'); rid = m.get('id'); p = m.get('params', {})
    log(m)
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': rid, 'result': {'protocolVersion': 1, 'agentCapabilities': {'loadSession': True, 'sessionCapabilities': {'list': {}, 'load': {}}}, 'authMethods': [{'id': 'oauth-personal', 'name': 'Log in with Google'}]}})
    elif method == 'authenticate':
        if os.path.exists('signed-out'):
            send({'jsonrpc': '2.0', 'id': rid, 'error': {'code': -32800, 'message': 'Sign-in was cancelled.'}})
        else:
            authenticated = True
            send({'jsonrpc': '2.0', 'id': rid, 'result': {}})
    elif not authenticated:
        send({'jsonrpc': '2.0', 'id': rid, 'error': {'code': -32000, 'message': 'Authentication required'}})
    elif method == 'session/new':
        send({'jsonrpc': '2.0', 'id': rid, 'result': dict(config, sessionId='conv-live')})
    elif method == 'session/set_config_option':
        for option in config['configOptions']:
            if option['id'] == p['configId']: option['currentValue'] = p['value']
        send({'jsonrpc': '2.0', 'id': rid, 'result': {'configOptions': config['configOptions']}})
    elif method == 'session/prompt' and p['prompt'][0]['text'].startswith('run:'):
        # agy 1.4 asks for its run_command tool with the tool's own input
        # schema; `run:` carries the CommandLine, `run:` alone omits it.
        prompt = rid
        raw = {'WaitMsBeforeAsync': 5000, 'toolSummary': 'Check the working tree'}
        if p['prompt'][0]['text'][4:]: raw['CommandLine'] = p['prompt'][0]['text'][4:]
        send({'jsonrpc': '2.0', 'id': 'perm-1', 'method': 'session/request_permission', 'params': {'sessionId': p['sessionId'],
              'toolCall': {'toolCallId': 'call-1', 'kind': 'execute', 'title': 'run_command', 'rawInput': raw},
              'options': [{'optionId': 'allow', 'kind': 'allow_once', 'name': 'Allow'}, {'optionId': 'allow_always', 'kind': 'allow_always', 'name': 'Always allow'}, {'optionId': 'reject', 'kind': 'reject_once', 'name': 'Reject'}]}})
    elif method is None and rid == 'perm-1':
        if 'result' in m:
            send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': 'conv-live', 'update': {'sessionUpdate': 'tool_call_update', 'toolCallId': 'call-1', 'status': 'completed'}}})
        send({'jsonrpc': '2.0', 'id': prompt, 'result': {'stopReason': 'end_turn'}})
    elif method == 'session/prompt':
        send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': p['sessionId'], 'update': {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': 'PONG'}}}})
        send({'jsonrpc': '2.0', 'id': rid, 'result': {'stopReason': 'end_turn', 'usage': {'inputTokens': 3, 'outputTokens': 1, 'totalTokens': 4}}})
"#;

/// agy 1.4's `session/request_permission` for `run_command`: the `rawInput`
/// is the tool's own input, recorded from a real conversation store as
/// `{"CommandLine": …, "WaitMsBeforeAsync": 5000, "toolSummary": …}`; it has
/// no ACP `command` field.
fn agy_shell_permission(raw_input: Value) -> Value {
    json!({
        "sessionId": "conv-live",
        "toolCall": {"toolCallId": "call-1", "kind": "execute", "title": "run_command", "rawInput": raw_input},
        "options": [
            {"optionId": "allow", "kind": "allow_once", "name": "Allow"},
            {"optionId": "allow_always", "kind": "allow_always", "name": "Always allow"},
            {"optionId": "reject", "kind": "reject_once", "name": "Reject"}
        ]
    })
}

#[test]
fn run_command_permissions_take_the_command_line_and_refuse_anything_else() {
    use super::driver::AntigravityProvider;
    use crate::agents::adapters::acp::{mapper, session::AcpProvider};
    let agy = AntigravityProvider::PERMISSION_FIELDS;
    for (raw_input, expected) in [
        (
            json!({"CommandLine": "git status -s", "WaitMsBeforeAsync": 5000, "toolSummary": "Check the working tree"}),
            Some("git status -s"),
        ),
        (json!({"command": "pwd"}), Some("pwd")),
        (
            json!({"CommandLine": "  ", "WaitMsBeforeAsync": 5000}),
            None,
        ),
        (
            json!({"WaitMsBeforeAsync": 5000, "toolSummary": "Check the working tree"}),
            None,
        ),
        (json!({"CommandLine": ["git", "status"]}), None),
        (Value::Null, None),
    ] {
        let parsed = mapper::permission(json!(1), &agy_shell_permission(raw_input.clone()), agy);
        match expected {
            Some(command) => {
                let parsed = parsed.unwrap_or_else(|error| panic!("{raw_input}: {error}"));
                assert_eq!(parsed.request.action, "shell");
                assert_eq!(parsed.request.resources, [command]);
            }
            None => assert!(parsed.is_err(), "{raw_input} must not parse"),
        }
    }
    // The field is agy's, not a guess every ACP agent gets.
    assert!(mapper::permission(
        json!(1),
        &agy_shell_permission(json!({"CommandLine": "pwd"})),
        mapper::PERMISSION_FIELDS
    )
    .is_err());
}

#[tokio::test]
async fn run_command_permission_reaches_the_app_and_an_unreadable_one_fails_the_turn() {
    use crate::agents::domain::PermissionDecision;
    use std::os::unix::fs::PermissionsExt;
    let root = scratch();
    let binary = root.0.join("agy");
    std::fs::write(&binary, FAKE_AGY).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let driver = AntigravityDriver::new(
        binary.to_string_lossy().into_owned(),
        root.0.to_string_lossy().into_owned(),
        Arc::new(MemoryMirror::for_agent("antigravity")),
        tokio::sync::broadcast::channel(256).0,
    );
    let id = driver
        .create_session(None, None, None)
        .await
        .unwrap()
        .asid
        .0;
    let (driver_ref, id_ref) = (&driver, &id);
    let settled = |expected: AgentSessionStatus| async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let info = driver_ref.get_session(id_ref).await.unwrap();
                if info.status == expected {
                    break info;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    };

    driver
        .send_prompt(&id, "run:git status -s", &[], None)
        .await
        .unwrap();
    let pending = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let pending = driver.get_pending_permissions(&id).await.unwrap();
            if !pending.is_empty() {
                break pending;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(pending[0].action, "shell");
    assert_eq!(pending[0].resources, ["git status -s"]);
    driver
        .reply_permission(&id, &pending[0].id, PermissionDecision::Allow, None)
        .await
        .unwrap();
    let info = settled(AgentSessionStatus::Idle).await;
    assert!(info.error.is_none());

    // No command text at all: refused, and the turn says so instead of
    // ending as if the agent had simply said nothing.
    driver.send_prompt(&id, "run:", &[], None).await.unwrap();
    let info = settled(AgentSessionStatus::Failed).await;
    let error = info.error.unwrap();
    assert_eq!(error.name, "AcpPermissionUnreadable");
    assert!(
        error
            .message
            .starts_with("Antigravity asked to run `execute`"),
        "{}",
        error.message
    );
    assert!(driver
        .get_pending_permissions(&id)
        .await
        .unwrap()
        .is_empty());
    let answers: Vec<Value> = std::fs::read_to_string(root.0.join("requests.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|r: &Value| r["id"] == "perm-1")
        .collect();
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0]["result"]["outcome"]["optionId"], "allow");
    assert_eq!(answers[1]["error"]["code"], -32602);

    // The next turn starts clean.
    driver.send_prompt(&id, "ping", &[], None).await.unwrap();
    assert!(settled(AgentSessionStatus::Idle).await.error.is_none());
    driver.shutdown().await;
}

const FAKE_AGY_1_5: &str = r#"#!/usr/bin/env python3
import json, os, sys
def send(v): print(json.dumps(v), flush=True)
def log(v):
    with open('requests.jsonl', 'a') as f: f.write(json.dumps(v) + '\n')
active_prompt_id = None
waiting_perm = False
for line in sys.stdin:
    m = json.loads(line); method = m.get('method'); rid = m.get('id'); p = m.get('params', {})
    log(m)
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': rid, 'result': {
            'protocolVersion': 1,
            'agentInfo': {'name': 'Antigravity ACP Server', 'version': '1.5.30'},
            'agentCapabilities': {
                'loadSession': True,
                'promptCapabilities': {'image': True, 'embeddedContext': True},
                'sessionCapabilities': {'list': {}, 'load': {}, 'resume': {}, 'fork': {}},
                '_meta': {'antigravity': {'tier': True, 'turnUsage': True}},
            },
            'authMethods': [{'id': 'oauth-personal', 'name': 'Continue with Google'}],
        }})
    elif method == 'authenticate':
        send({'jsonrpc': '2.0', 'id': rid, 'result': {}})
    elif method == 'session/new':
        send({'jsonrpc': '2.0', 'id': rid, 'result': {
            'sessionId': 'conv-steer',
            'configOptions': [{'id': 'model', 'category': 'model', 'type': 'select', 'currentValue': 'gemini-4-neon', 'options': [{'value': 'gemini-4-neon', 'name': 'Gemini 4 Neon'}]}],
        }})
    elif method == 'session/prompt':
        text = p['prompt'][0]['text']
        if waiting_perm:
            send({'jsonrpc': '2.0', 'id': rid, 'error': {'code': -32603, 'message': "Can't add this prompt: waiting for a permission or question answer"}})
            continue
        if active_prompt_id is not None:
            # Supersede the previous prompt lease immediately, keeping the turn running.
            send({'jsonrpc': '2.0', 'id': active_prompt_id, 'result': {'stopReason': 'end_turn', 'usage': {'inputTokens': 10, 'outputTokens': 5, 'totalTokens': 15}}})
        active_prompt_id = rid
        if text == 'hold':
            send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': 'conv-steer', 'update': {'sessionUpdate': 'tool_call', 'toolCallId': 'call-sleep', 'kind': 'execute', 'title': 'sleep 5', 'status': 'in_progress'}}})
        elif text == 'ask-perm':
            waiting_perm = True
            send({'jsonrpc': '2.0', 'id': 'perm-1', 'method': 'session/request_permission', 'params': {
                'sessionId': 'conv-steer',
                'toolCall': {'toolCallId': 'call-perm', 'kind': 'execute', 'title': 'run_command', 'rawInput': {'CommandLine': 'echo hi'}},
                'options': [{'optionId': 'allow', 'kind': 'allow_once', 'name': 'Allow'}, {'optionId': 'reject', 'kind': 'reject_once', 'name': 'Reject'}],
            }})
        elif text == 'finish':
            send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': 'conv-steer', 'update': {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': 'STEERED_DONE'}}}})
            send({'jsonrpc': '2.0', 'id': active_prompt_id, 'result': {'stopReason': 'end_turn', 'usage': {'inputTokens': 12, 'outputTokens': 4, 'totalTokens': 16}}})
            active_prompt_id = None
        else:
            send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': 'conv-steer', 'update': {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': f'ACK:{text} '}}}})
    elif method is None and rid == 'perm-1':
        waiting_perm = False
        send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': 'conv-steer', 'update': {'sessionUpdate': 'tool_call_update', 'toolCallId': 'call-perm', 'status': 'completed'}}})
"#;

#[cfg(unix)]
#[tokio::test]
async fn agy_1_5_steers_running_turns_and_flushes_deferred_steers_after_permission_reply() {
    use crate::agents::domain::PermissionDecision;
    use std::os::unix::fs::PermissionsExt;

    let root = scratch();
    let binary = root.0.join("fake-agy-1-5");
    std::fs::write(&binary, FAKE_AGY_1_5).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (tx, _) = tokio::sync::broadcast::channel(128);
    let driver = AntigravityDriver::new(
        binary.to_string_lossy().into_owned(),
        root.0.to_string_lossy().into_owned(),
        Arc::new(MemoryMirror::for_agent("antigravity")),
        tx,
    );
    let info = driver.create_session(None, None, None).await.unwrap();
    let id = info.asid.0.clone();

    // 1. Start a running turn (`hold`), steer a plain prompt mid-turn, hold an
    //    explicit `queue` prompt in the inbox, promote it with `steer`, then finish.
    driver.send_prompt(&id, "hold", &[], None).await.unwrap();
    assert_eq!(
        driver.get_session(&id).await.unwrap().status,
        AgentSessionStatus::Busy
    );

    driver
        .send_prompt(&id, "mid-turn-1", &[], None)
        .await
        .unwrap();
    // Even after the superseded first lease resolves, the session stays Busy.
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        driver.get_session(&id).await.unwrap().status,
        AgentSessionStatus::Busy
    );
    assert!(driver.get_inbox(&id).await.unwrap().is_empty());

    // Explicit `queue` waits in the inbox until promoted or turn end.
    driver
        .send_prompt(&id, "queued-later", &[], Some("queue"))
        .await
        .unwrap();
    let inbox = driver.get_inbox(&id).await.unwrap();
    assert_eq!(inbox.len(), 1);
    let inbox_id = inbox[0]["id"].as_str().unwrap().to_owned();
    driver
        .set_inbox_delivery(&id, &inbox_id, "steer")
        .await
        .unwrap();
    assert!(driver.get_inbox(&id).await.unwrap().is_empty());

    // 2. When a tool permission is pending, a mid-turn send defers in the
    //    inbox instead of hitting `-32603` and flushes immediately once answered.
    driver
        .send_prompt(&id, "ask-perm", &[], Some("steer"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while driver
            .get_pending_permissions(&id)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    driver.send_prompt(&id, "finish", &[], None).await.unwrap();
    assert_eq!(
        driver.get_inbox(&id).await.unwrap().len(),
        1,
        "prompt sent while permission waits must defer cleanly instead of failing"
    );

    let perms = driver.get_pending_permissions(&id).await.unwrap();
    driver
        .reply_permission(&id, &perms[0].id, PermissionDecision::Allow, None)
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        while driver.get_session(&id).await.unwrap().status != AgentSessionStatus::Idle {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(driver.get_inbox(&id).await.unwrap().is_empty());

    let prompts: Vec<String> = std::fs::read_to_string(root.0.join("requests.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|r| r["method"] == "session/prompt")
        .filter_map(|r| r["params"]["prompt"][0]["text"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        prompts,
        ["hold", "mid-turn-1", "queued-later", "ask-perm", "finish"]
    );

    driver.shutdown().await;
}

#[tokio::test]
async fn login_gates_sessions_and_choices_reach_agy_with_muqun_tools() {
    use std::os::unix::fs::PermissionsExt;
    let root = scratch();
    let binary = root.0.join("agy");
    std::fs::write(&binary, FAKE_AGY).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let driver = AntigravityDriver::new(
        binary.to_string_lossy().into_owned(),
        root.0.to_string_lossy().into_owned(),
        Arc::new(MemoryMirror::for_agent("antigravity")),
        tokio::sync::broadcast::channel(256).0,
    );
    let muqun = json!([{"type":"http","name":"muqun","url":"http://127.0.0.1:1/mcp","headers":[]}]);
    driver.set_mcp_servers(muqun.clone());

    std::fs::write(root.0.join("signed-out"), b"").unwrap();
    match driver.create_session(None, None, None).await {
        Err(AgentError::NotAvailable(message)) => assert_eq!(message, NOT_SIGNED_IN),
        other => panic!("expected the sign-in refusal, got {other:?}"),
    }
    std::fs::remove_file(root.0.join("signed-out")).unwrap();

    let low = ModelRef {
        provider_id: "antigravity".into(),
        model_id: "flash".into(),
        variant: Some("low".into()),
    };
    let info = driver.create_session(None, Some(&low), None).await.unwrap();
    let id = info.asid.0.clone();
    let catalog = driver
        .get_catalog_for_session(Some(&id), None)
        .await
        .unwrap();
    let models: Vec<_> = catalog
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    assert_eq!(models, ["flash"], "1.3's suffixed ids are not offered");
    driver
        .send_prompt(&id, "Reply with exactly PONG", &[], None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while driver.get_session(&id).await.unwrap().status != AgentSessionStatus::Idle {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let requests: Vec<Value> = std::fs::read_to_string(root.0.join("requests.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let of = |method: &str| -> Vec<&Value> {
        requests.iter().filter(|r| r["method"] == method).collect()
    };
    assert_eq!(
        of("session/new").len(),
        1,
        "no session opens while signed out"
    );
    assert_eq!(of("session/new")[0]["params"]["mcpServers"], muqun);
    assert!(of("session/set_config_option")
        .iter()
        .any(|r| r["params"]["configId"] == "thought_level" && r["params"]["value"] == "low"));
    assert_eq!(of("session/prompt").len(), 1);

    // Deleting the live session stops its ACP process and invokes `agy conversations clean --yes -- <id>`.
    driver.delete_session(&id).await.unwrap();
    // Deleting an unloaded saved session works directly via CLI without spawning ACP,
    // while a missing saved session maps cleanly to `SessionNotFound`.
    driver.delete_session("saved-conv-1").await.unwrap();
    assert!(matches!(
        driver.delete_session("missing-saved").await,
        Err(AgentError::SessionNotFound(ref s)) if s == "missing-saved"
    ));
    let cleaned: Vec<Value> = std::fs::read_to_string(root.0.join("cleaned.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let cleaned_ids: Vec<_> = cleaned.iter().filter_map(|v| v["id"].as_str()).collect();
    assert_eq!(cleaned_ids, [id.as_str(), "saved-conv-1", "missing-saved"]);

    driver.shutdown().await;
}
