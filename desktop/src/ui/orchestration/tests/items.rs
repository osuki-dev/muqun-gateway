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
}

#[test]
fn a_pathological_view_parses_to_a_bounded_result() {
    let mut deep = serde_json::json!("x");
    for _ in 0..60 {
        deep = serde_json::json!({ "a": deep });
    }
    let mut items = vec![
        serde_json::json!({"task_id": "deep", "title": deep}),
        serde_json::json!({"task_id": "wide", "result": {"files": vec!["f"; 3000]}}),
    ];
    items.extend((2..5000).map(|i| serde_json::json!({"task_id": format!("t{i}"), "role": "bot"})));
    let run = serde_json::json!({"command": "c", "at_ms": 1});
    let view = serde_json::json!({
        "items": items,
        "gates": {"verification": "failed", "runs": vec![run; 3000]},
        "requirements": vec![serde_json::json!({"text": "r"}); 3000],
    });

    let v2 = parse_v2(&view);

    // The first LIST_CAP elements are read; the two oversized ones are dropped.
    assert_eq!(v2.items.len(), LIST_CAP - 2);
    assert_eq!(v2.items[0].task_id, "t2");
    assert_eq!(v2.requirements.len(), LIST_CAP);
    // Gates too large to read fall back to their defaults.
    assert!(v2.gates.runs.is_empty());
    assert_eq!(v2.gates.verification, "pending");
}
