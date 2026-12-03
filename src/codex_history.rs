//! Project the surviving Codex conversation while retaining every imported row.
//! Checkpoints and rollbacks affect replay eligibility, never archival evidence.
use super::{extract_codex_response_item, ImportDiagnostics, LineOutcome, SessionTurn};
use serde_json::{json, Value};

pub(super) fn reconstruct(
    turns: &mut Vec<SessionTurn>,
    diag: &mut ImportDiagnostics,
    history_mode: &str,
) {
    let checkpoint = select_checkpoint(turns, history_mode);
    let original = std::mem::take(turns);
    let mut active: Vec<usize> = Vec::new();
    for (position, mut turn) in original.into_iter().enumerate() {
        if checkpoint.is_some_and(|cp| position < cp) {
            exclude(&mut turn, "replaced_by_compaction");
            turns.push(turn);
            continue;
        }
        let index = turns.len();
        turns.push(turn);
        if turns[index].record_type == "compacted" {
            if checkpoint == Some(position) {
                if let Some(replacement) = valid_replacement(&turns[index].raw["payload"]).cloned()
                {
                    for (replacement_index, entry) in replacement.into_iter().enumerate() {
                        let (payload, metadata) = if entry.get("item").is_some() {
                            (
                                entry["item"].clone(),
                                entry.get("metadata").cloned().unwrap_or(Value::Null),
                            )
                        } else {
                            (entry, Value::Null)
                        };
                        project_item(
                            turns,
                            &mut active,
                            index,
                            payload,
                            metadata,
                            replacement_index,
                            diag,
                        );
                    }
                } else if let Some(summary) = legacy_summary(&turns[index]).map(str::to_string) {
                    project_item(
                        turns,
                        &mut active,
                        index,
                        json!({"type":"message", "role":"user", "content":[{"type":"input_text", "text":summary}]}),
                        Value::Null,
                        0,
                        diag,
                    );
                    if let Some(last) = active.last() {
                        turns[*last].role = Some("summary".into());
                    }
                    diag.warnings.push(format!("Line {}: legacy compaction projected from its plaintext summary; prior history remains archived.", turns[index].source_line));
                }
            } else if valid_replacement(&turns[index].raw["payload"]).is_none()
                && legacy_summary(&turns[index]).is_none()
            {
                diag.warnings.push(format!("Line {}: invalid compaction checkpoint; source data retained without replacing active history.", turns[index].source_line));
            }
            continue;
        }
        if event_type(&turns[index]) == "thread_rolled_back" {
            match rollback_count(&turns[index]) {
                Some(n) => rollback(turns, &mut active, n),
                None => diag.warnings.push(format!(
                    "Line {}: invalid rollback num_turns; history left intact.",
                    turns[index].source_line
                )),
            }
        } else if matches!(
            turns[index].role.as_deref(),
            Some("user" | "assistant" | "tool" | "developer" | "summary")
        ) {
            active.push(index);
        }
    }
    diag.turns_imported = turns.len();
}

fn project_item(
    turns: &mut Vec<SessionTurn>,
    active: &mut Vec<usize>,
    checkpoint: usize,
    payload: Value,
    metadata: Value,
    replacement_index: usize,
    diag: &mut ImportDiagnostics,
) {
    let source = &turns[checkpoint];
    let wrapper = json!({"type":"response_item", "timestamp":source.timestamp, "payload":payload, "metadata":metadata});
    let LineOutcome::Turn(mut projected, _, _, warning) =
        extract_codex_response_item(wrapper, source.source_line, source.raw_sha256.clone())
    else {
        return;
    };
    if !projected.annotations.is_object() {
        projected.annotations = json!({});
    }
    projected.annotations["replacement_index"] = json!(replacement_index);
    projected.annotations["compaction_source_line"] = json!(source.source_line);
    if let Some(model) = source.annotations.get("source_model") {
        projected.annotations["source_model"] = model.clone();
    }
    if let Some(warning) = warning {
        diag.warnings.push(warning);
    }
    if matches!(
        projected.role.as_deref(),
        Some("user" | "assistant" | "tool" | "developer" | "summary")
    ) {
        active.push(turns.len());
    }
    turns.push(projected);
}

fn select_checkpoint(turns: &[SessionTurn], history_mode: &str) -> Option<usize> {
    let latest = turns.iter().rposition(|t| t.record_type == "compacted")?;
    let payload = &turns[latest].raw["payload"];
    if valid_replacement(payload).is_some()
        && payload["window_number"].as_u64().is_some()
        && (history_mode == "paginated" || payload["resume_metadata"].is_object())
    {
        return Some(latest);
    }
    let has_starts = turns
        .iter()
        .any(|t| matches!(event_type(t), "task_started" | "turn_started"));
    let mut pending: u64 = 0;
    let (mut has_user, mut candidate) = (false, None);
    for (i, turn) in turns.iter().enumerate().rev() {
        if turn.record_type == "compacted"
            && candidate.is_none()
            && (valid_replacement(&turn.raw["payload"]).is_some() || legacy_summary(turn).is_some())
        {
            candidate = Some(i);
        }
        if event_type(turn) == "thread_rolled_back" {
            pending = pending.saturating_add(rollback_count(turn).unwrap_or(0));
        }
        let boundary = instruction_boundary(turn);
        has_user |= boundary;
        if matches!(event_type(turn), "task_started" | "turn_started") || (!has_starts && boundary)
        {
            if pending > 0 {
                if has_user {
                    pending -= 1;
                }
            } else if candidate.is_some() {
                return candidate;
            }
            has_user = false;
            candidate = None;
        }
    }
    if pending == 0 {
        candidate
    } else {
        None
    }
}

fn valid_replacement(payload: &Value) -> Option<&Vec<Value>> {
    payload["replacement_history"].as_array().filter(|items| {
        items.iter().all(|entry| {
            let item = entry.get("item").unwrap_or(entry);
            let Some(kind) = item.get("type").and_then(Value::as_str) else {
                return false;
            };
            !kind.is_empty()
                && (kind != "message"
                    || (item["role"].is_string()
                        && (item["content"].is_string()
                            || item["content"]
                                .as_array()
                                .is_some_and(|blocks| blocks.iter().all(valid_message_block)))))
        })
    })
}

fn valid_message_block(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("text" | "input_text" | "output_text") => block["text"].is_string(),
        Some("refusal") => block["refusal"].is_string() || block["text"].is_string(),
        Some(kind) => !kind.is_empty(), // Unknown typed blocks remain archival evidence.
        None => false,
    }
}

fn legacy_summary(turn: &SessionTurn) -> Option<&str> {
    turn.raw["payload"]["replacement_history"]
        .is_null()
        .then(|| turn.raw["payload"]["message"].as_str())
        .flatten()
        .filter(|s| !s.is_empty())
}

fn rollback_count(turn: &SessionTurn) -> Option<u64> {
    (event_type(turn) == "thread_rolled_back")
        .then(|| turn.raw["payload"]["num_turns"].as_u64())
        .flatten()
        .filter(|n| *n <= u32::MAX as u64)
}

fn event_type(turn: &SessionTurn) -> &str {
    if turn.raw["type"] == "event_msg" {
        turn.raw["payload"]["type"].as_str().unwrap_or("")
    } else {
        ""
    }
}

fn exclude(turn: &mut SessionTurn, reason: &str) {
    if !turn.annotations.is_object() {
        turn.annotations = json!({});
    }
    turn.annotations["excluded_reason"] = json!(reason);
}

fn rollback(turns: &mut [SessionTurn], active: &mut Vec<usize>, n: u64) {
    if n == 0 {
        return;
    }
    let boundaries: Vec<usize> = active
        .iter()
        .enumerate()
        .filter_map(|(i, &t)| instruction_boundary(&turns[t]).then_some(i))
        .collect();
    let Some(&first) = boundaries.first() else {
        return;
    };
    let mut cut = if n >= boundaries.len() as u64 {
        first
    } else {
        boundaries[boundaries.len() - n as usize]
    };
    let order = input_order(&turns[active[cut]]);
    while cut > first {
        let previous = &turns[active[cut - 1]];
        if previous.raw["metadata"]["realtime_session_end_input"] == true {
            break;
        }
        if (previous.role.as_deref() == Some("user") && contextual_user(previous))
            || contextual_developer(previous)
        {
            cut -= 1;
        } else {
            break;
        }
    }
    for &index in &active[cut..] {
        exclude(&mut turns[index], "rolled_back");
    }
    active.truncate(cut);
    active.retain(|&index| {
        let turn = &mut turns[index];
        let remove = order.is_some_and(|boundary| input_order(turn).is_some_and(|o| o >= boundary))
            && (turn.role.as_deref() == Some("assistant")
                || turn.raw["payload"]["type"] == "function_call");
        if remove {
            exclude(turn, "rolled_back_acceptance_order");
        }
        !remove
    });
}

fn input_order(turn: &SessionTurn) -> Option<u64> {
    let metadata = &turn.raw["metadata"];
    if metadata["inherited_user_message"] == true {
        None
    } else {
        metadata["user_input_order"].as_u64()
    }
}

fn instruction_boundary(turn: &SessionTurn) -> bool {
    if turn.raw["metadata"]["realtime_session_end_input"] == true {
        return false;
    }
    if turn.annotations["agent_message"] == true {
        return true;
    }
    if turn.role.as_deref() == Some("assistant") {
        if turn.content_blocks.len() != 1
            || !matches!(
                turn.content_blocks[0]["type"].as_str(),
                Some("input_text" | "output_text")
            )
        {
            return false;
        }
        return turn
            .content
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .is_some_and(|v| {
                v["author"].is_string()
                    && v["recipient"].is_string()
                    && v["content"].is_string()
                    && v["trigger_turn"].is_boolean()
            });
    }
    turn.role.as_deref() == Some("user") && turn.tool_results.is_empty() && !contextual_user(turn)
        && !turn.content.as_deref().unwrap_or("").starts_with("Another language model started to solve this problem and produced a summary of its thinking process.")
}

fn contextual_user(turn: &SessionTurn) -> bool {
    if turn.content_blocks.is_empty() {
        return false;
    }
    turn.content_blocks.iter().all(|block| {
        let Some(text) = block.get("text").and_then(Value::as_str) else {
            return false;
        };
        if text.trim().is_empty() {
            return true;
        }
        let lower = text.trim().to_lowercase();
        [
            ("# agents.md instructions", "</instructions>"),
            ("<environment_context>", "</environment_context>"),
            (
                "<agent_message_board_notification>",
                "</agent_message_board_notification>",
            ),
            ("<skill>", "</skill>"),
            ("<user_shell_command>", "</user_shell_command>"),
            ("<turn_aborted>", "</turn_aborted>"),
            ("<subagent_notification>", "</subagent_notification>"),
            ("<recommended_plugins>", "</recommended_plugins>"),
            ("<codex_internal_context", "</codex_internal_context>"),
            ("<goal_context>", "</goal_context>"),
        ]
        .iter()
        .any(|(start, end)| lower.starts_with(start) && lower.ends_with(end))
            || lower
                .strip_prefix("<external_")
                .and_then(|s| s.split_once('>'))
                .is_some_and(|(key, _)| lower.ends_with(&format!("</external_{key}>")))
            || [
                "Warning: The maximum number of unified exec processes",
                "Warning: apply_patch was requested via ",
                "Warning: Your account was flagged for potentially high-risk cyber activity",
            ]
            .iter()
            .any(|p| text.trim().starts_with(p))
    })
}

fn contextual_developer(turn: &SessionTurn) -> bool {
    if turn.role.as_deref() != Some("developer") {
        return false;
    }
    let prefixes = [
        "<permissions instructions>",
        "approved command prefix saved:",
        "<model_switch>",
        "<managed_developer_instructions>",
        "<persistent_mode>",
        "<apps_instructions>",
        "<catalog_apps_instructions>",
        "<collaboration_mode>",
        "<multi_agent_role>",
        "<multi_agent_mode>",
        "<environments_instructions>",
        "<git_attribution>",
        "<plugins_instructions>",
        "<realtime_conversation>",
        "<skills_instructions>",
        "<tools>",
        "<personality_spec>",
        "<token_budget>",
        "<context_window>",
        "<context_window_guidance>",
        "<rollout_budget>",
    ];
    turn.content_blocks.iter().any(|b| {
        b.get("text").and_then(Value::as_str).is_some_and(|s| {
            prefixes
                .iter()
                .any(|p| s.trim_start().to_lowercase().starts_with(p))
        })
    }) || turn.raw["payload"]["internal_chat_message_metadata_passthrough"]["content_item_kinds"]
        .as_array()
        .is_some_and(|kinds| {
            kinds
                .iter()
                .any(|k| k == "permissions.approved_command_prefix_saved")
        })
}
