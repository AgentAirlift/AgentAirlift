use super::*;

fn import_records(records: Vec<Value>) -> (Vec<SessionTurn>, ImportDiagnostics) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollout.jsonl");
    let text = records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&path, text).unwrap();
    import_session(&path).unwrap()
}

fn item(payload: Value) -> Value {
    json!({"type":"response_item", "timestamp":"2026-12-01T00:00:00Z", "payload":payload})
}

fn message(role: &str, text: &str) -> Value {
    item(json!({"type":"message", "role":role, "content":[{"type":"input_text", "text":text}]}))
}

fn event(role: &str, text: &str) -> Value {
    json!({"type":"event_msg", "timestamp":"2026-12-01T00:00:01Z",
        "payload":{"type":if role == "user" {"user_message"} else {"agent_message"}, "message":text}})
}

#[test]
fn codex_function_calls_and_outputs_are_structured() {
    let (turns, diag) = import_records(vec![
        message("user", "Run the tests"),
        item(
            json!({"type":"function_call", "name":"functions.exec_command", "call_id":"call_1", "arguments":"{\"cmd\":\"cargo test\"}"}),
        ),
        item(
            json!({"type":"function_call_output", "call_id":"call_1", "output":[{"type":"input_text", "text":"all tests passed"}]}),
        ),
    ]);
    assert_eq!(turns[1].tool_calls.len(), 1);
    assert_eq!(turns[1].tool_calls[0]["input"]["cmd"], "cargo test");
    assert_eq!(turns[1].tool_calls[0]["id"], "call_1");
    assert_eq!(turns[2].role.as_deref(), Some("tool"));
    assert_eq!(turns[2].tool_results[0]["tool_use_id"], "call_1");
    assert!(turns[2]
        .content
        .as_deref()
        .unwrap()
        .contains("all tests passed"));
    assert!(diag.accounting_balanced);
}

#[test]
fn codex_custom_and_search_calls_keep_inputs_and_results() {
    let (turns, _) = import_records(vec![
        item(
            json!({"type":"custom_tool_call", "name":"apply_patch", "call_id":"patch", "input":"*** Begin Patch\n*** End Patch"}),
        ),
        item(
            json!({"type":"custom_tool_call_output", "call_id":"patch", "output":{"content":"patched", "success":true}}),
        ),
        item(json!({"type":"tool_search_call", "call_id":"search", "arguments":{"query":"files"}})),
        item(
            json!({"type":"tool_search_output", "call_id":"search", "tools":[{"name":"find_file"}]}),
        ),
    ]);
    assert_eq!(
        turns[0].tool_calls[0]["input"]["input"],
        "*** Begin Patch\n*** End Patch"
    );
    assert!(turns[1].content.as_deref().unwrap().contains("patched"));
    assert_eq!(turns[2].tool_calls[0]["name"], "tool_search");
    assert!(turns[3].tool_results[0]["content"]
        .to_string()
        .contains("find_file"));
}

#[test]
fn codex_mirrors_prefer_rich_response_in_either_order() {
    for response_first in [false, true] {
        let mut response = message("user", "Inspect this image");
        response["payload"]["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"input_image", "image_url":"data:image/png;base64,aGVsbG8="}));
        let mirror = event("user", "Inspect this image");
        let pair = if response_first {
            vec![response, mirror]
        } else {
            vec![mirror, response]
        };
        let (turns, diag) = import_records(pair);
        assert_eq!(turns.len(), 1, "response_first={response_first}");
        assert_eq!(turns[0].record_type, "response_item");
        assert_eq!(turns[0].content_blocks.len(), 2);
        assert_eq!(diag.intentionally_skipped_records, 1);
        assert!(diag.accounting_balanced);
    }
}

#[test]
fn codex_repeated_prompts_are_not_globally_deduplicated() {
    let (turns, diag) = import_records(vec![
        event("user", "continue"),
        message("user", "continue"),
        message("assistant", "Working"),
        event("user", "continue"),
        message("user", "continue"),
    ]);
    assert_eq!(
        turns
            .iter()
            .filter(|t| t.role.as_deref() == Some("user"))
            .count(),
        2
    );
    assert_eq!(diag.intentionally_skipped_records, 2);
    assert!(diag.accounting_balanced);
}

#[test]
fn codex_unknown_and_encrypted_items_are_evidence_not_empty_assistants() {
    let (turns, diag) = import_records(vec![
        item(json!({"type":"reasoning", "encrypted_content":"opaque-ciphertext"})),
        item(json!({"type":"future_item", "payload":{"retained":true}})),
    ]);
    assert!(turns.iter().all(|t| t.role.as_deref() == Some("metadata")));
    assert_eq!(
        turns[0].raw["payload"]["encrypted_content"],
        "opaque-ciphertext"
    );
    assert_eq!(turns[1].raw["payload"]["payload"]["retained"], true);
    assert!(diag.warnings.iter().any(|w| w.contains("future_item")));
}

#[test]
fn codex_invalid_tool_arguments_remain_visible() {
    let (turns, _) = import_records(vec![item(
        json!({"type":"function_call", "name":"exec", "call_id":"x", "arguments":"{unfinished"}),
    )]);
    assert_eq!(turns[0].tool_calls[0]["input"]["arguments"], "{unfinished");
}

#[test]
fn codex_agent_messages_and_web_queries_remain_readable() {
    let (turns, _) = import_records(vec![
        item(
            json!({"type":"agent_message", "author":"worker", "recipient":"root", "content":[{"type":"input_text", "text":"Tests passed"}]}),
        ),
        json!({"type":"inter_agent_communication", "payload":{"author":"worker", "recipient":"root", "content":"Review complete"}}),
        item(
            json!({"type":"web_search_call", "action":{"type":"search", "queries":["Rust docs"]}}),
        ),
    ]);
    assert_eq!(turns[0].role.as_deref(), Some("user"));
    assert!(turns[0].content.as_deref().unwrap().contains("worker"));
    assert_eq!(turns[1].role.as_deref(), Some("user"));
    assert!(turns[2].content.as_deref().unwrap().contains("Rust docs"));
}

fn active_text(turns: &[SessionTurn]) -> Vec<&str> {
    turns
        .iter()
        .filter(|t| {
            t.annotations["excluded_reason"].is_null()
                && matches!(t.role.as_deref(), Some("user" | "assistant" | "summary"))
        })
        .filter_map(|t| t.content.as_deref())
        .collect()
}

fn control(kind: &str, n: u64) -> Value {
    json!({"type":"event_msg", "payload":{"type":kind, "num_turns":n}})
}

#[test]
fn codex_checkpoint_replaces_active_history_without_erasing_evidence() {
    let (turns, diag) = import_records(vec![
        json!({"type":"session_meta", "payload":{"history_mode":"paginated"}}),
        json!({"type":"turn_context", "payload":{"model":"source-model"}}),
        message("user", "obsolete objective"),
        message("assistant", "obsolete response"),
        json!({"type":"compacted", "payload":{"window_number":1, "replacement_history":[
            {"type":"message", "role":"user", "content":[{"type":"input_text", "text":"retained objective"}]},
            {"item":{"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"retained state"}]}, "metadata":{"user_input_order":1}}
        ]}}),
        message("user", "continue from saved state"),
    ]);
    assert_eq!(
        active_text(&turns),
        vec![
            "retained objective",
            "retained state",
            "continue from saved state"
        ]
    );
    assert!(turns
        .iter()
        .any(|t| t.content.as_deref() == Some("obsolete response")));
    let projected = turns
        .iter()
        .find(|t| t.content.as_deref() == Some("retained state"))
        .unwrap();
    assert_eq!(projected.annotations["replacement_index"], 1);
    assert_eq!(projected.annotations["source_model"], "source-model");
    assert_eq!(diag.turns_imported, turns.len());
    assert!(diag.accounting_balanced);
}

#[test]
fn codex_rollback_does_not_count_context_wrappers_as_user_turns() {
    let (turns, diag) = import_records(vec![
        message("user", "keep this"),
        message("assistant", "kept answer"),
        message("user", "undo this"),
        message("assistant", "undone answer"),
        message(
            "user",
            "<environment_context>new state</environment_context>",
        ),
        control("thread_rolled_back", 1),
    ]);
    assert_eq!(active_text(&turns), vec!["keep this", "kept answer"]);
    assert!(turns
        .iter()
        .any(|t| t.content.as_deref() == Some("undone answer")));
    assert!(diag.accounting_balanced);
}

#[test]
fn codex_rollback_skips_a_checkpoint_in_an_undone_turn() {
    let (turns, _) = import_records(vec![
        control("task_started", 0),
        message("user", "first request"),
        event("user", "first request"),
        message("assistant", "first answer"),
        control("task_started", 0),
        message("user", "second request"),
        event("user", "second request"),
        json!({"type":"compacted", "payload":{"replacement_history":[
            {"type":"message", "role":"user", "content":[{"type":"input_text", "text":"undone checkpoint"}]}
        ]}}),
        control("thread_rolled_back", 1),
        message("user", "replacement request"),
    ]);
    assert_eq!(
        active_text(&turns),
        vec!["first request", "first answer", "replacement request"]
    );
}

#[test]
fn codex_rollback_removes_early_outputs_at_the_same_acceptance_order() {
    let first = message("user", "first");
    let mut early = message("assistant", "early output for undone input");
    early["metadata"] = json!({"user_input_order":2});
    let mut undone = message("user", "second");
    undone["metadata"] = json!({"user_input_order":2});
    let (turns, _) = import_records(vec![first, early, undone, control("thread_rolled_back", 1)]);
    assert_eq!(active_text(&turns), vec!["first"]);
}

#[test]
fn codex_plaintext_compaction_keeps_summary_and_reports_projection() {
    let (turns, diag) = import_records(vec![
        message("user", "old request"),
        message("assistant", "old answer"),
        json!({"type":"compacted", "payload":{"message":"Saved summary: tests still need running"}}),
        message("user", "continue"),
    ]);
    assert_eq!(
        active_text(&turns),
        vec!["Saved summary: tests still need running", "continue"]
    );
    assert!(diag
        .warnings
        .iter()
        .any(|w| w.contains("legacy compaction")));
    assert!(diag.accounting_balanced);
}

#[test]
fn codex_malformed_rollback_warns_without_removing_history() {
    let (turns, diag) = import_records(vec![
        message("user", "keep me"),
        json!({"type":"event_msg", "payload":{"type":"thread_rolled_back", "num_turns":-1}}),
    ]);
    assert_eq!(active_text(&turns), vec!["keep me"]);
    assert!(diag.warnings.iter().any(|w| w.contains("invalid rollback")));
}

#[test]
fn codex_batched_mirrors_pair_each_occurrence_once() {
    for response_first in [false, true] {
        let mut events = vec![event("user", "A"), event("user", "B"), event("user", "A")];
        let mut responses = vec![
            message("user", "A"),
            message("user", "B"),
            message("user", "A"),
        ];
        let records = if response_first {
            responses.append(&mut events);
            responses
        } else {
            events.append(&mut responses);
            events
        };
        let (turns, diag) = import_records(records);
        assert_eq!(active_text(&turns), vec!["A", "B", "A"]);
        assert_eq!(diag.intentionally_skipped_records, 3);
    }
}

#[test]
fn codex_event_images_survive_without_a_response_attachment() {
    for mirrored in [false, true] {
        let mut prompt = event("user", "inspect");
        prompt["payload"]["images"] = json!(["data:image/png;base64,AAAA"]);
        let mut records = vec![prompt];
        if mirrored {
            records.push(message("user", "inspect"));
        }
        let (turns, _) = import_records(records);
        assert!(turns[0]
            .content_blocks
            .iter()
            .any(|b| b["type"] == "input_image" && b["image_url"] == "data:image/png;base64,AAAA"));
    }
}

#[test]
fn codex_invalid_replacement_does_not_erase_active_history() {
    for replacement in [
        json!([null]),
        json!([{"item":7}]),
        json!([{"type":"message", "role":"user", "content":null}]),
    ] {
        let (turns, diag) = import_records(vec![
            message("user", "keep"),
            json!({"type":"compacted", "payload":{"window_number":2, "resume_metadata":{}, "replacement_history":replacement}}),
        ]);
        assert_eq!(active_text(&turns), vec!["keep"]);
        assert!(diag
            .warnings
            .iter()
            .any(|w| w.contains("invalid compaction")));
    }
}

#[test]
fn codex_only_valid_rollback_events_change_active_history() {
    for invalid in [
        item(json!({"type":"thread_rolled_back", "num_turns":1})),
        control("thread_rolled_back", u32::MAX as u64 + 1),
    ] {
        let (turns, diag) = import_records(vec![message("user", "keep"), invalid]);
        assert_eq!(active_text(&turns), vec!["keep"]);
        assert!(!diag.warnings.is_empty());
    }
}

#[test]
fn codex_assistant_json_examples_are_not_agent_turn_boundaries() {
    let (turns, _) = import_records(vec![
        message("user", "keep"),
        message("user", "undo"),
        message(
            "assistant",
            r#"{"author":"Jane","recipient":"Jack","subject":"example"}"#,
        ),
        control("thread_rolled_back", 1),
    ]);
    assert_eq!(active_text(&turns), vec!["keep"]);
}

#[test]
fn codex_mixed_context_and_request_is_a_user_turn() {
    let mut mixed = message("user", "<environment_context>context</environment_context>");
    mixed["payload"]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"input_text", "text":"undo this request"}));
    let (turns, _) = import_records(vec![
        message("user", "keep"),
        message("assistant", "kept"),
        mixed,
        control("thread_rolled_back", 1),
    ]);
    assert_eq!(active_text(&turns), vec!["keep", "kept"]);
}

#[test]
fn codex_rollback_invalidates_plaintext_compaction_in_an_undone_turn() {
    let (turns, _) = import_records(vec![
        message("user", "keep"),
        message("assistant", "kept"),
        message("user", "undo"),
        json!({"type":"compacted", "payload":{"message":"summary includes undone work"}}),
        control("thread_rolled_back", 1),
    ]);
    assert_eq!(active_text(&turns), vec!["keep", "kept"]);
}

#[test]
fn source_annotations_cannot_hide_active_canonical_messages() {
    let mut source = message("user", "keep");
    source["airlift"] = json!({"excluded_reason":"source-owned extension"});
    source["source_airlift"] = json!({"other":"source data"});
    let (turns, _) = import_records(vec![source]);
    let (canonical, _, _) = crate::canonical::normalize_turns(turns, "codex");
    assert!(canonical[0].metadata["airlift"]["excluded_reason"].is_null());
    assert_eq!(
        canonical[0].metadata["source_airlift"]["other"],
        "source data"
    );
    assert!(canonical[0]
        .metadata
        .to_string()
        .contains("source-owned extension"));
}

#[test]
fn codex_mixed_role_batches_match_inside_an_explicit_turn() {
    let (turns, diag) = import_records(vec![
        control("task_started", 0),
        event("user", "hi"),
        event("assistant", "hello"),
        message("user", "hi"),
        message("assistant", "hello"),
    ]);
    assert_eq!(active_text(&turns), vec!["hi", "hello"]);
    assert_eq!(diag.intentionally_skipped_records, 2);
}

#[test]
fn codex_malformed_checkpoint_blocks_do_not_replace_conversation() {
    for content in [json!([null]), json!([{"type":"input_text"}])] {
        let (turns, diag) = import_records(vec![
            message("user", "keep"),
            json!({"type":"compacted", "payload":{
            "replacement_history":[{"type":"message", "role":"user", "content":content}]}}),
        ]);
        assert_eq!(active_text(&turns), vec!["keep"]);
        assert!(diag
            .warnings
            .iter()
            .any(|w| w.contains("invalid compaction")));
    }
}

#[test]
fn codex_encoded_agent_messages_require_the_full_protocol_shape() {
    for body in [
        r#"{"author":"/root","recipient":"/root/a","content":"a letter"}"#,
        r#"{"author":"/root","recipient":"/root/a","content":"a letter","trigger_turn":"true"}"#,
    ] {
        let (turns, _) = import_records(vec![
            message("user", "keep"),
            message("user", "undo"),
            message("assistant", body),
            control("thread_rolled_back", 1),
        ]);
        assert_eq!(active_text(&turns), vec!["keep"]);
    }
    let actual = r#"{"author":"/root","recipient":"/root/a","content":"agent instruction","trigger_turn":false}"#;
    let (turns, _) = import_records(vec![
        message("user", "keep"),
        message("assistant", actual),
        control("thread_rolled_back", 1),
    ]);
    assert_eq!(active_text(&turns), vec!["keep"]);
}
