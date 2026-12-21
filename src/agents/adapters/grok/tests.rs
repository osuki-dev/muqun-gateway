use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::driver::parse_login_status;
#[cfg(unix)]
use super::driver::NOT_SIGNED_IN;
use super::{store, GrokDriver};
use crate::agents::adapters::memory_mirror::MemoryMirror;
use crate::agents::domain::{AgentSessionStatus, ModelRef};
#[cfg(unix)]
use crate::agents::ports::agent::AgentError;
use crate::agents::ports::agent::AgentPort;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn scratch() -> Scratch {
    let path = std::env::temp_dir().join(format!("muqun-cursor-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    Scratch(path)
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[test]
fn listing_reads_titled_sessions_newest_first() {
    let root = scratch();
    // (folder, meta.json, has store)
    for (id, meta, store) in [
        (
            "a-old",
            r#"{"schemaVersion":1,"cwd":"/work/app","title":"Fix the build"}"#,
            true,
        ),
        (
            "b-new",
            r#"{"schemaVersion":1,"cwd":"/work/other","title":"PONG"}"#,
            true,
        ),
        (
            "c-untitled",
            r#"{"schemaVersion":1,"cwd":"/work/app"}"#,
            false,
        ),
        (
            "d-relative",
            r#"{"schemaVersion":1,"cwd":"work","title":"Relative"}"#,
            false,
        ),
        ("e-broken", "{", false),
        (
            "bad.id",
            r#"{"schemaVersion":1,"cwd":"/work/app","title":"Bad id"}"#,
            false,
        ),
    ] {
        let folder = root.0.join(id);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("meta.json"), meta).unwrap();
        if store {
            std::fs::write(folder.join("store.db"), b"").unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let stop = CancellationToken::new();
    let rows = store::list_at(&root.0, None, &stop).unwrap();
    let ids: Vec<_> = rows
        .iter()
        .map(|row| row["sessionId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["b-new", "a-old"]);
    assert_eq!(rows[1]["cwd"], "/work/app");
    assert_eq!(rows[1]["title"], "Fix the build");
    assert!(rows[1]["updatedAt"].as_str().unwrap().ends_with('Z'));
    let scoped = store::list_at(&root.0, Some("/work/app"), &stop).unwrap();
    assert_eq!(scoped.len(), 1);
    assert!(store::list_at(&root.0.join("absent"), None, &stop)
        .unwrap()
        .is_empty());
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

/// A Cursor `store.db` in `folder` holding `messages` in order.
fn write_store(folder: &std::path::Path, id: &str, messages: &[Value]) {
    std::fs::create_dir_all(folder).unwrap();
    let db = rusqlite::Connection::open(folder.join("store.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);
         CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);",
    )
    .unwrap();
    let mut root_blob = vec![0x50, 0x01];
    for (index, message) in messages.iter().enumerate() {
        let id = [index as u8; 32];
        db.execute(
            "INSERT INTO blobs VALUES (?1, ?2)",
            rusqlite::params![hex::encode(id), serde_json::to_vec(message).unwrap()],
        )
        .unwrap();
        root_blob.extend(field(1, &id));
    }
    root_blob.extend(field(9, b"file:///work/app"));
    db.execute(
        "INSERT INTO blobs VALUES ('root', ?1)",
        rusqlite::params![root_blob],
    )
    .unwrap();
    db.execute(
        "INSERT INTO meta VALUES ('0', ?1)",
        [hex::encode(
            json!({"agentId":id,"latestRootBlobId":"root"}).to_string(),
        )],
    )
    .unwrap();
}

fn query(text: &str) -> Value {
    json!({"role":"user","content":[{"type":"text","text":format!("<timestamp>now</timestamp>\n<user_query>\n{text}\n</user_query>")}]})
}

fn reply(text: &str) -> Value {
    json!({"role":"assistant","content":[{"type":"reasoning","text":""},{"type":"text","text":text}]})
}

#[test]
fn recovery_evidence_is_one_entry_per_prompt_with_the_last_reply() {
    let root = scratch();
    let messages = [
        json!({"role":"system","content":"You are an AI coding assistant"}),
        json!({"role":"user","content":"<user_info>\nOS Version: test\n</user_info>"}),
        query("first"),
        reply("one"),
        query("second"),
        json!({"role":"assistant","content":[{"type":"tool-call","toolName":"Shell"}]}),
        json!({"role":"tool","content":[{"type":"tool-result"}]}),
        reply("two"),
    ];
    write_store(&root.0.join("conv-1"), "conv-1", &messages);
    let stop = CancellationToken::new();
    let snapshot = store::snapshot_at(&root.0, "conv-1", &stop).unwrap();
    assert_eq!(
        snapshot.entries,
        [
            json!({"user":"first","replies":["one"],"roles":["user","assistant"]}),
            json!({"user":"second","replies":["two"],"roles":["user","assistant","tool","assistant"]}),
        ]
    );
    assert_eq!(snapshot.last_user.as_deref(), Some("second"));
    assert_eq!(snapshot.last_assistant.as_deref(), Some("two"));
    assert!(store::snapshot_at(&root.0, "missing", &stop).is_err());
}

#[test]
fn store_photos_become_timeline_attachments() {
    let root = scratch();
    // 1×1 PNG; Cursor persists images as hex Uint8Array blobs beside the query.
    const PNG: &str = "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789a63000100000500010d0a2db40000000049454e44ae426082";
    let messages = [json!({
        "role": "user",
        "content": [
            {"type": "image", "image": {"__type": "Uint8Array", "hex": PNG}},
            {"type": "text", "text": "<timestamp>now</timestamp>\n<user_query>\n[Image #1] look\n</user_query>"}
        ]
    })];
    write_store(&root.0.join("photo-1"), "photo-1", &messages);
    let stop = CancellationToken::new();
    let snapshot = store::snapshot_at(&root.0, "photo-1", &stop).unwrap();
    let attachments = snapshot.entries[0]["attachments"].as_array().unwrap();
    assert_eq!(attachments.len(), 1);
    let path = attachments[0].as_str().unwrap();
    assert!(
        std::path::Path::new(path).is_file(),
        "materialized photo missing: {path}"
    );
    let rows = store::timeline_of(&snapshot);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].attachments.as_deref(),
        Some([path.to_owned()].as_slice())
    );
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[test]
fn a_terminal_chat_is_listed_by_its_first_prompt_and_read_as_a_timeline() {
    let chats = scratch();
    let folder = chats.0.join("0123abcd");
    let messages = [query("Fix the build"), reply("Done"), query("Thanks")];
    for (id, meta) in [
        (
            "held",
            r#"{"schemaVersion":1,"hasConversation":true,"cwd":"/work/app"}"#,
        ),
        (
            "helper",
            r#"{"schemaVersion":1,"cwd":"/work/app","isSubagent":true}"#,
        ),
    ] {
        write_store(&folder.join(id), id, &messages);
        std::fs::write(folder.join(id).join("meta.json"), meta).unwrap();
    }
    let stop = CancellationToken::new();
    let ids = ["held", "helper", "absent"].map(String::from);
    let rows = store::terminal_sessions_at(&chats.0, &ids, &stop);
    assert_eq!(
        rows.len(),
        1,
        "a subagent's or a missing chat is not listed"
    );
    assert_eq!(
        (&rows[0]["sessionId"], &rows[0]["cwd"], &rows[0]["title"]),
        (&json!("held"), &json!("/work/app"), &json!("Fix the build"))
    );
    let snapshot = store::snapshot_at(&folder, "held", &stop).unwrap();
    let rows: Vec<_> = store::timeline_of(&snapshot)
        .into_iter()
        .map(|item| match item.part {
            crate::agents::domain::AgentPart::Text { text } => (item.role, text),
            part => panic!("unexpected {part:?}"),
        })
        .collect();
    use crate::agents::domain::TimelineRole::{Assistant, User};
    assert_eq!(
        rows,
        [
            (User, "Fix the build".to_owned()),
            (Assistant, "Done".to_owned()),
            (User, "Thanks".to_owned()),
        ]
    );
}

#[test]
fn login_status_reads_only_an_explicit_answer() {
    for (output, expected) in [
        (
            &b"\xe2\x9c\x93 Logged in as user@example.com\n"[..],
            Some(true),
        ),
        (
            &b"{\n  \"status\": \"authenticated\",\n  \"isAuthenticated\": true\n}\n"[..],
            Some(true),
        ),
        (b"note\n{\"isAuthenticated\": false}", Some(false)),
        (b"Not logged in\n", Some(false)),
        (b"Error: Not signed in. Run `grok login`\n", Some(false)),
        (b"{\"status\":\"unknown\"}", None),
    ] {
        assert_eq!(parse_login_status(output), expected);
    }
}

const FAKE_AGENT: &str = r#"#!/usr/bin/env python3
import json, os, sys
here = os.path.dirname(os.path.abspath(__file__))
def send(v): print(json.dumps(v), flush=True)
def log(v):
    with open(os.path.join(here, 'requests.jsonl'), 'a') as f: f.write(json.dumps(v) + '\n')
if sys.argv[1:] == ['whoami']:
    if os.path.exists(os.path.join(here, 'signed-out')):
        print('Not logged in')
    else:
        print('✓ Logged in as test@example.com')
    sys.exit(0)
assert sys.argv[1:] in (['agent', '--no-leader', 'stdio'], ['agent', '--always-approve', '--no-leader', 'stdio']), sys.argv
models = [{'value': 'default', 'name': 'Auto'}, {'value': 'grok-4.7', 'name': 'Grok 4.7'}]
config = {'modes': {'currentModeId': 'default', 'availableModes': [{'id': 'default', 'name': 'Agent'}]},
          'models': {'currentModelId': 'default', 'availableModels': [{'modelId': m['value'], 'name': m['name'], '_meta': {'totalContextTokens': 256000, 'reasoningEfforts': [{'id': 'low', 'value': 'low', 'label': 'Low', 'default': False}, {'id': 'high', 'value': 'high', 'label': 'High', 'default': True}], 'reasoningEffort': 'high'}} for m in models]},
          'configOptions': [{'id': 'model', 'category': 'model', 'type': 'select', 'currentValue': 'default', 'options': models},
                            {'id': 'reasoning_effort', 'category': 'reasoning_effort', 'type': 'select', 'currentValue': 'high', 'options': [{'value': 'low', 'name': 'Low'}, {'value': 'high', 'name': 'High'}]}]}
for line in sys.stdin:
    m = json.loads(line); method = m.get('method'); rid = m.get('id'); p = m.get('params', {})
    log(m)
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': rid, 'result': {'protocolVersion': 1, 'agentCapabilities': {'loadSession': True, 'promptCapabilities': {'image': True}, 'sessionCapabilities': {'list': {}}}, 'authMethods': [{'id': 'cached_token', 'name': 'cached_token'}], '_meta': {'modelState': config['models'], 'availableCommands': [{'name': 'compact', 'description': 'Compress conversation history'}]}}})
    elif method == 'session/new':
        send({'jsonrpc': '2.0', 'id': rid, 'result': dict(config, sessionId='conv-live')})
    elif method == 'session/set_config_option':
        for option in config['configOptions']:
            if option['id'] == p['configId']: option['currentValue'] = p['value']
        send({'jsonrpc': '2.0', 'id': rid, 'result': {'configOptions': config['configOptions']}})
    elif method == 'session/prompt':
        send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': p['sessionId'], 'update': {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': 'PONG'}}}})
        send({'jsonrpc': '2.0', 'id': rid, 'result': {'stopReason': 'end_turn'}})
"#;

#[cfg(unix)]
#[tokio::test]
async fn signed_out_starts_no_child_and_choices_reach_grok_with_muqun_tools() {
    use std::os::unix::fs::PermissionsExt;
    let root = scratch();
    let binary = root.0.join("grok");
    std::fs::write(&binary, FAKE_AGENT).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let driver = GrokDriver::new(
        binary.to_string_lossy().into_owned(),
        root.0.to_string_lossy().into_owned(),
        Arc::new(MemoryMirror::for_agent("grok")),
        tokio::sync::broadcast::channel(256).0,
    );
    let muqun = json!([{"type":"http","name":"muqun","url":"http://127.0.0.1:1/mcp","headers":[]}]);
    driver.set_mcp_servers(muqun.clone());

    std::fs::write(root.0.join("signed-out"), b"").unwrap();
    match driver.create_session(None, None, None).await {
        Err(AgentError::NotAvailable(message)) => assert_eq!(message, NOT_SIGNED_IN),
        other => panic!("expected the sign-in refusal, got {other:?}"),
    }
    assert!(!root.0.join("requests.jsonl").exists(), "no ACP child ran");
    std::fs::remove_file(root.0.join("signed-out")).unwrap();

    // Cold pre-session global catalog works directly from `initialize`.
    let cold = driver.available_catalog(None).await.unwrap();
    assert_eq!(cold.models.len(), 2);
    assert_eq!(cold.models[1].id, "grok-4.7");
    assert_eq!(cold.models[1].limit, Some(json!({"context": 256000})));
    assert_eq!(cold.commands.len(), 1);
    let _ = std::fs::remove_file(root.0.join("requests.jsonl"));

    let grok47 = ModelRef {
        provider_id: "grok".into(),
        model_id: "grok-4.7".into(),
        variant: Some("low".into()),
    };
    let info = driver
        .create_session(None, Some(&grok47), None)
        .await
        .unwrap();
    let id = info.asid.0.clone();
    let catalog = driver
        .get_catalog_for_session(Some(&id), None)
        .await
        .unwrap();
    let models: Vec<_> = catalog
        .models
        .iter()
        .map(|model| model.name.as_str())
        .collect();
    assert_eq!(models, ["Auto", "Grok 4.7"]);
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
    let methods: Vec<_> = requests
        .iter()
        .filter_map(|r| r["method"].as_str())
        .take(2)
        .collect();
    assert_eq!(methods, ["initialize", "session/new"]);
    let of = |method: &str| -> Vec<&Value> {
        requests.iter().filter(|r| r["method"] == method).collect()
    };
    assert_eq!(of("session/new")[0]["params"]["mcpServers"], muqun);
    assert!(of("session/set_config_option")
        .iter()
        .any(|r| { r["params"]["configId"] == "model" && r["params"]["value"] == "grok-4.7" }));
    assert!(of("session/set_config_option").iter().any(|r| {
        r["params"]["configId"] == "reasoning_effort" && r["params"]["value"] == "low"
    }));
    assert_eq!(of("session/prompt").len(), 1);
    driver.shutdown().await;
}

/// Real turns through `grok agent stdio` on Grok Build's Auto model.
#[tokio::test]
#[ignore = "runs real Grok Build turns (Auto model)"]
async fn real_turn_retires_lists_and_reloads() {
    use crate::agents::domain::{AgentPart, RuntimeReason, SessionQuery};
    let cwd = std::env::var("GROK_ACP_TEST_WORKSPACE").expect("workspace");
    let binary = crate::agents::tasks::find_on_path("grok").expect("grok");
    let driver = GrokDriver::new(
        binary.to_string_lossy().into_owned(),
        cwd.clone(),
        Arc::new(MemoryMirror::for_agent("grok")),
        tokio::sync::broadcast::channel(1024).0,
    );
    driver.set_idle_timeout(Duration::from_secs(1));
    let auto = ModelRef {
        provider_id: "grok".into(),
        model_id: "default".into(),
        variant: None,
    };
    let info = driver
        .create_session(Some(&cwd), Some(&auto), None)
        .await
        .unwrap();
    let id = info.asid.0.clone();
    let idle = |driver: Arc<GrokDriver>, id: String| async move {
        tokio::time::timeout(Duration::from_secs(180), async {
            loop {
                let info = driver.get_session(&id).await.unwrap();
                if info.status == AgentSessionStatus::Idle {
                    break;
                }
                assert!(info.error.is_none(), "{:?}", info.error);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .unwrap();
    };
    driver
        .send_prompt(
            &id,
            "Remember the codeword ZEBRA. Reply with exactly OK",
            &[],
            None,
        )
        .await
        .unwrap();
    idle(driver.clone(), id.clone()).await;
    tokio::time::timeout(Duration::from_secs(100), async {
        loop {
            let info = driver.get_session(&id).await.unwrap();
            if info.runtime.and_then(|r| r.reason) == Some(RuntimeReason::NotLoaded) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("idle child retired");
    assert!(!driver.has_live_stream());
    let listed = driver
        .list_sessions(&SessionQuery {
            directory: Some(cwd.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(listed.iter().any(|row| row.asid.0 == id));
    driver
        .send_prompt(
            &id,
            "What was the codeword? Reply with only the codeword.",
            &[],
            None,
        )
        .await
        .unwrap();
    idle(driver.clone(), id.clone()).await;
    let rows = driver.get_timeline(&id, 100).await.unwrap();
    let texts: Vec<_> = rows
        .iter()
        .filter_map(|row| match &row.part {
            AgentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        texts
            .iter()
            .any(|text| text.contains("ZEBRA") && !text.contains("Remember")),
        "{texts:?}"
    );
    driver.shutdown().await;
}
