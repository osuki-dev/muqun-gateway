use super::*;

fn full_view() -> serde_json::Value {
    serde_json::json!({
        "rev": 7,
        "hold": {"kind": "paused", "mode": "freeze", "at_ms": 1000, "settled": false},
        "items": [
            {
                "task_id": "t1", "asid": "s-bot-2", "role": "bot", "title": "Parser", "state": "working",
                "status": {"kind": "running"},
                "agent": {"agent": "codex", "model": "openai/gpt-x", "variant": "high"},
                "attempt": 2,
                "attempts": [
                    {"n": 1, "asid": "s-bot-1", "agent": "claude", "model": "anthropic/m1", "started_ms": 10,
                     "ended_ms": 20, "end_reason": {"kind": "quota", "resets_at_ms": null}},
                    {"n": 2, "agent": {"agent": "codex", "model": "openai/gpt-x"},
                     "model": "openai/gpt-x", "started_ms": 30, "ended_ms": null, "end_reason": null}
                ],
                "spec": {"depends_on": [], "verify": ["cargo test"], "isolation": "auto"},
                "result": null, "worktree": null, "merge": null,
                "changes": {"files": 3, "additions": 40, "deletions": 2}
            },
            {
                "task_id": "t2", "role": "bot", "title": "View", "state": "done",
                "status": {"kind": "settled", "state": "done"},
                "agent": null, "attempt": 1, "attempts": [],
                "spec": {"isolation": "worktree"},
                "result": {"files": ["a.rs"], "verification": [], "open_issues": [], "review": null, "question": null},
                "worktree": {"dir": "/tmp/w2", "branch": "run/t2", "base": "abc"},
                "merge": {"kind": "conflict", "files": ["src/a.rs", "src/b.rs"]},
                "changes": null
            }
        ],
        "gates": {
            "verification": "failed",
            "runs": [{"command": "cargo test", "task_id": "v1", "exit_code": 101,
                      "fingerprint": "f1", "at_ms": 50, "item": null}],
            "review": "changes_requested",
            "reviewer": {"agent": "claude", "model": "anthropic/m2"},
            "verdict": {"outcome": "changes_requested", "summary": "Two issues",
                        "issues": [{"severity": "high", "file": "src/a.rs", "line": 4, "note": "unchecked"}]}
        },
        "requirements": [{"text": "Also cover the empty case", "at_ms": 60, "delivered": false}]
    })
}

#[test]
fn parse_v2_reads_items_gates_and_hold() {
    let v2 = parse_v2(&full_view());

    assert_eq!(v2.hold.kind, "paused");
    assert_eq!(v2.hold.mode.as_deref(), Some("freeze"));
    assert_eq!(v2.items.len(), 2);
    let first = &v2.items[0];
    assert_eq!(first.attempt, 2);
    let ns: Vec<u32> = first.attempts.iter().map(|a| a.n).collect();
    assert_eq!(ns, [1, 2]);
    assert_eq!(first.attempts[0].end_reason.as_deref(), Some("quota"));
    assert_eq!(first.attempts[1].agent.as_deref(), Some("codex"));
    assert_eq!(first.asid.as_deref(), Some("s-bot-2"));
    assert_eq!(first.attempts[0].asid.as_deref(), Some("s-bot-1"));
    assert_eq!(v2.items[1].asid, None);
    let merge = v2.items[1].merge.as_ref().expect("merge");
    assert_eq!(merge.kind, "conflict");
    assert_eq!(merge.files, ["src/a.rs", "src/b.rs"]);
    assert_eq!(v2.items[1].status.kind, "settled");
    assert_eq!(v2.items[1].status.state.as_deref(), Some("done"));
    assert_eq!(v2.gates.verification, "failed");
    assert_eq!(v2.gates.runs[0].exit_code, Some(101));
    assert_eq!(v2.gates.review, "changes_requested");
    assert_eq!(v2.gates.verdict.as_ref().map(|v| v.issues.len()), Some(1));
    assert_eq!(v2.requirements.len(), 1);
}

#[test]
fn a_view_without_v2_keys_parses_to_empty() {
    let v2 = parse_v2(&serde_json::json!({"rev": 3, "run": {"id": "o_1"}, "subtasks": []}));

    assert!(v2.items.is_empty());
    assert!(v2.requirements.is_empty());
    assert_eq!(v2.hold.kind, "none");
    assert_eq!(v2.gates.verification, "pending");
    assert_eq!(v2.gates.review, "pending");
    // A run that never saw a view holds the same value.
    assert_eq!(parse_v2(&serde_json::json!({})), MaoV2::default());
}

#[test]
fn an_unknown_item_status_is_kept_as_text_not_dropped() {
    let mut view = full_view();
    view["items"][0]["status"] = serde_json::json!({"kind": "parked", "since_ms": 5});
    // A null or a wrong type in a non-optional position loses only that field.
    view["items"][1]["status"] = serde_json::Value::Null;
    view["items"][1]["attempt"] = serde_json::json!("two");
    view["items"][1]["merge"]["files"] = serde_json::json!(["src/a.rs", 7, null]);
    view["gates"]["runs"] = serde_json::json!([null, {"command": "make check", "at_ms": "soon"}]);
    view["hold"] = serde_json::Value::Null;

    let v2 = parse_v2(&view);

    assert_eq!(v2.items.len(), 2);
    assert_eq!(v2.items[0].status.kind, "parked");
    let second = &v2.items[1];
    assert_eq!(second.title, "View");
    assert_eq!(second.attempt, 0);
    assert_eq!(
        second.merge.as_ref().map(|m| m.files.clone()),
        Some(vec!["src/a.rs".to_string()])
    );
    assert_eq!(v2.gates.runs.len(), 1);
    assert_eq!(v2.gates.runs[0].command, "make check");
    assert_eq!(v2.gates.verification, "failed");
    assert_eq!(v2.hold.kind, "none");
}

#[test]
fn a_stored_run_with_an_unreadable_v2_still_loads() {
    let raw = r#"[
        {"id": "o_a", "computer": "local", "goal": "one", "coder_asid": "s1",
         "v2": {"hold": 5, "items": [{"task_id": "t1", "status": "odd", "attempts": {"n": 1}}],
                "gates": [], "requirements": "none"}},
        {"id": "o_b", "computer": "local", "goal": "two", "coder_asid": "s2", "v2": 12}
    ]"#;

    let runs = parse_persisted_runs(raw);

    let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["o_a", "o_b"]);
    assert_eq!(runs[0].v2.items.len(), 1);
    assert_eq!(runs[0].v2.items[0].task_id, "t1");
    // What the Desktop writes, it reads back unchanged.
    let live = parse_v2(&full_view());
    assert_eq!(parse_v2(&serde_json::to_value(&live).unwrap()), live);
}

#[test]
fn a_pathological_view_parses_to_a_bounded_result() {
    let mut deep = serde_json::json!("x");
    for _ in 0..60 {
        deep = serde_json::json!({ "a": deep });
    }
    // Padding that is not an object must not take the place of real items.
    let mut items: Vec<serde_json::Value> = (0..1000).map(|i| serde_json::json!(i)).collect();
    items.push(serde_json::json!({"task_id": "deep", "role": "bot", "title": deep}));
    items.push(serde_json::json!({
        "task_id": "wide", "title": "Generated files", "status": {"kind": "running"},
        "result": {"files": vec!["f"; 3000]},
        "attempts": vec![serde_json::json!({"n": 1}); 3000],
    }));
    items.extend((2..5000).map(|i| serde_json::json!({"task_id": format!("t{i}")})));
    let view = serde_json::json!({
        "items": items,
        "requirements": vec![serde_json::json!({"text": "r"}); 3000],
    });

    let v2 = parse_v2(&view);

    assert_eq!(v2.items.len(), LIST_CAP);
    assert_eq!(v2.items_truncated, 5000 - LIST_CAP as u64);
    // An oversized item is shortened, never removed.
    assert_eq!(v2.items[0].task_id, "deep");
    assert_eq!(v2.items[0].role, "bot");
    let wide = &v2.items[1];
    assert_eq!(wide.title, "Generated files");
    assert_eq!(wide.status.kind, "running");
    assert_eq!(wide.result.as_ref().map(|r| r.files.len()), Some(LIST_CAP));
    assert_eq!(wide.attempts.len(), LIST_CAP);
    assert_eq!(v2.requirements.len(), LIST_CAP);
    assert_eq!(v2.requirements_truncated, 3000 - LIST_CAP as u64);
    // A count near the limit never overflows.
    let huge = MaoV2 {
        items_truncated: u64::MAX,
        ..v2
    };
    assert_eq!(super::super::items_view::item_count(&huge), u64::MAX);
}

#[test]
fn oversized_gates_keep_their_status_and_the_newest_runs() {
    let mut runs: Vec<serde_json::Value> = (0..250)
        .map(|i| serde_json::json!({"command": "cargo test", "exit_code": 1, "at_ms": i}))
        .collect();
    runs.extend([serde_json::json!(null), serde_json::json!(7)]);
    let issue = serde_json::json!({"severity": "high", "note": "n"});
    let view = serde_json::json!({"gates": {
        "verification": "failed",
        "review": "changes_requested",
        "runs": runs,
        "verdict": {"outcome": "changes_requested", "summary": "s", "issues": vec![issue; 3000]},
    }});

    let gates = parse_v2(&view).gates;

    assert_eq!(gates.verification, "failed");
    assert_eq!(gates.review, "changes_requested");
    assert_eq!(gates.runs.len(), LIST_CAP);
    assert_eq!(gates.runs_truncated, 50);
    assert_eq!(gates.runs.first().map(|r| r.at_ms), Some(50));
    assert_eq!(gates.runs.last().map(|r| r.at_ms), Some(249));
    let verdict = gates.verdict.expect("verdict");
    assert_eq!(verdict.outcome, "changes_requested");
    assert_eq!(verdict.issues.len(), LIST_CAP);
}

#[test]
fn labels_drop_hidden_characters_and_keep_ordinary_text() {
    let label = super::super::items_view::label;

    assert_eq!(label("safe\u{202E}txt.exe", 100), "safetxt.exe");
    assert_eq!(
        label("Fix\u{E0049}\u{E0067}\u{FE0F}\u{00AD} tests", 100),
        "Fix tests"
    );
    assert_eq!(label("one\ntwo\r\n\u{0007}three", 100), "one two three");
    assert_eq!(
        label("cargo test -- src/**/x.rs `git status -s`", 100),
        "cargo test -- src/**/x.rs `git status -s`"
    );
    assert_eq!(
        label("a\u{2028}b\u{FEFF}c\u{2060}d\u{180E}e\u{3164}f", 100),
        "a bcdef"
    );
    assert_eq!(label("abcdefgh", 5), "abcd…");
}

#[test]
fn only_a_known_session_id_offers_open() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.sessions = vec![
        super::test_session("ses_1", "codex", "Bot"),
        super::test_session("ses 2", "codex", "Odd"),
    ];
    s.computer_data.entry("pc-b".into()).or_default().sessions =
        vec![super::test_session("ses_b", "codex", "Bot")];
    let here = MaoRun::default();
    let there = MaoRun {
        computer: "pc-b".into(),
        ..MaoRun::default()
    };
    let open =
        |run: &MaoRun, asid: &str| super::super::items_view::openable_session(&s, run, Some(asid));
    let at = |computer: &str, asid: &str| Some((computer.to_string(), asid.to_string()));

    assert_eq!(open(&here, "ses_1"), at("local", "ses_1"));
    assert_eq!(open(&here, "ses_9"), None);
    assert_eq!(open(&here, "ses 2"), None);
    assert_eq!(open(&here, "../ses_1"), None);
    // A run on another computer opens there, and never an id known only here.
    assert_eq!(open(&there, "ses_b"), at("pc-b", "ses_b"));
    assert_eq!(open(&there, "ses_1"), None);
}
