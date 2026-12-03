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
