use serde_json::Value;
use std::fs;
use std::process::Command;

fn read_json(path: &std::path::Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("read json")).expect("parse json")
}

fn read_jsonl(path: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(path)
        .expect("read jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse jsonl line"))
        .collect()
}

#[test]
fn migration_pipeline_enforces_ci_gate_invariants() {
    let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let bin = env!("CARGO_BIN_EXE_agent-airlift");
    let temp = tempfile::TempDir::new().expect("tempdir");
    let out = temp.path().join("airlift-out");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).expect("home");

    let output = Command::new(bin)
        .arg("migrate")
        .arg("--session")
        .arg(repo.join("examples/sessions/compact-boundary.jsonl"))
        .arg("--project")
        .arg(repo.join("examples/projects/tiny-rust-cli"))
        .arg("--out")
        .arg(&out)
        .arg("--source")
        .arg("claude-code")
        .arg("--targets")
        .arg("codex,claude-code,kiro,opencode")
        .arg("--provider-health")
        .arg("file")
        .arg("--provider-health-file")
        .arg(repo.join("examples/provider-health/degraded.marginlab.cached.json"))
        .env("HOME", &home)
        .output()
        .expect("run migration");

    assert!(
        output.status.success(),
        "migration failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        !home.join(".codex").exists(),
        "native install must be opt-in"
    );
    assert!(
        !home.join(".claude").exists(),
        "native install must be opt-in"
    );

    let gate = read_json(&out.join("audit/ci-gate.json"));
    assert_eq!(gate["passed"], true);
    assert_eq!(gate["checks"]["accounting_balanced"], true);
    assert_eq!(gate["checks"]["dropped_field_budget_clean"], true);
    assert_eq!(gate["checks"]["hashes_present"], true);
    assert_eq!(gate["checks"]["replay_hashes_match"], true);
    assert_eq!(gate["checks"]["exports_match_canonical"], true);

    let diagnostics = read_json(&out.join("audit/import-diagnostics.json"));
    assert_eq!(diagnostics["accounting_balanced"], true);
    assert_eq!(
        diagnostics["lines_read"].as_u64().unwrap(),
        diagnostics["mapped_records"].as_u64().unwrap()
            + diagnostics["intentionally_skipped_records"]
                .as_u64()
                .unwrap()
            + diagnostics["malformed_records"].as_u64().unwrap()
    );

    let dropped = read_json(&out.join("audit/dropped-fields.json"));
    assert!(dropped["unapproved_drops"].as_array().unwrap().is_empty());

    let canonical = read_json(&out.join("normalized/canonical-session.json"));
    let canonical_turns = canonical.as_array().expect("canonical array");
    assert!(
        !canonical_turns.is_empty(),
        "canonical session must not be empty"
    );
    for turn in canonical_turns {
        assert_eq!(turn["raw_sha256"].as_str().unwrap().len(), 64);
        assert_eq!(turn["canonical_sha256"].as_str().unwrap().len(), 64);
    }

    let replay = read_jsonl(&out.join("replay/agent-airlift.session.jsonl"));
    assert_eq!(replay.len(), canonical_turns.len());
    for (line, turn) in replay.iter().zip(canonical_turns.iter()) {
        assert_eq!(line["canonical_sha256"], turn["canonical_sha256"]);
        assert_eq!(
            line["canonical"]["canonical_sha256"],
            turn["canonical_sha256"]
        );
    }

    assert!(out.join("exports/HANDOFF.md").metadata().unwrap().len() > 0);
    assert!(out.join("exports/AGENTS.md").metadata().unwrap().len() > 0);
    assert!(out
        .join("exports/native/codex")
        .read_dir()
        .expect("codex native export")
        .next()
        .is_some());
    assert!(out
        .join("exports/native/claude-code")
        .read_dir()
        .expect("claude native export")
        .next()
        .is_some());
}

#[test]
fn migration_pipeline_preserves_real_claude_compact_summary_in_exports() {
    let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let bin = env!("CARGO_BIN_EXE_agent-airlift");
    let temp = tempfile::TempDir::new().expect("tempdir");
    let out = temp.path().join("airlift-out");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).expect("home");

    let output = Command::new(bin)
        .arg("migrate")
        .arg("--session")
        .arg(repo.join("examples/sessions/claude-compact-boundary-realistic.jsonl"))
        .arg("--project")
        .arg(repo.join("examples/projects/tiny-rust-cli"))
        .arg("--out")
        .arg(&out)
        .arg("--source")
        .arg("claude-code")
        .arg("--targets")
        .arg("codex")
        .arg("--provider-health")
        .arg("none")
        .env("HOME", &home)
        .output()
        .expect("run migration");

    assert!(
        output.status.success(),
        "migration failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let canonical = read_json(&out.join("normalized/canonical-session.json"));
    let summary = canonical
        .as_array()
        .unwrap()
        .iter()
        .find(|turn| turn["id"] == "u-real-compact-summary")
        .expect("summary turn");
    assert_eq!(summary["role"], "summary");
    assert_eq!(summary["record_type"], "compact_summary");
    assert!(summary["content"]
        .as_str()
        .unwrap()
        .contains("DECISION(api-v2): Keep API v2"));

    let handoff = fs::read_to_string(out.join("exports/HANDOFF.md")).expect("handoff");
    assert!(handoff.contains("DECISION(api-v2): Keep API v2"));
    let codex_export =
        fs::read_to_string(out.join("exports/codex-like.session.jsonl")).expect("codex export");
    assert!(codex_export.contains("compact_summary"));
    assert!(codex_export.contains("Continue preserving compaction summaries"));
}

#[test]
fn migration_pipeline_exports_canonical_sidecars_idempotently_for_all_targets() {
    let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let bin = env!("CARGO_BIN_EXE_agent-airlift");
    let temp = tempfile::TempDir::new().expect("tempdir");
    let out = temp.path().join("airlift-out");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).expect("home");

    let output = Command::new(bin)
        .arg("migrate")
        .arg("--session")
        .arg(repo.join("examples/sessions/claude-compact-boundary-realistic.jsonl"))
        .arg("--project")
        .arg(repo.join("examples/projects/tiny-rust-cli"))
        .arg("--out")
        .arg(&out)
        .arg("--source")
        .arg("claude-code")
        .arg("--targets")
        .arg("codex,claude-code,kiro,opencode")
        .arg("--provider-health")
        .arg("none")
        .env("HOME", &home)
        .output()
        .expect("run migration");

    assert!(
        output.status.success(),
        "migration failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let canonical = read_json(&out.join("normalized/canonical-session.json"));
    let canonical_turns = canonical.as_array().expect("canonical array").clone();

    let codex = read_jsonl(&out.join("exports/codex-like.session.jsonl"));
    let claude = read_jsonl(&out.join("exports/claude-code-like.session.jsonl"));
    let opencode = read_jsonl(&out.join("exports/opencode-like.session.jsonl"));
    let kiro = read_json(&out.join("exports/kiro-session.json"));

    for exported in [&codex[1..], &claude[1..], &opencode[1..]] {
        let sidecars: Vec<Value> = exported
            .iter()
            .map(|line| line["agent_airlift_canonical"].clone())
            .collect();
        assert_eq!(sidecars, canonical_turns);
    }

    let kiro_sidecars: Vec<Value> = kiro["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|turn| turn["agent_airlift_canonical"].clone())
        .collect();
    assert_eq!(kiro_sidecars, canonical_turns);

    let gate = read_json(&out.join("audit/ci-gate.json"));
    assert_eq!(gate["checks"]["exports_match_canonical"], true);
}

#[test]
fn codex_migration_hands_off_only_surviving_history_and_preserves_tools() {
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let session = temp.path().join("modern.jsonl");
    let project = temp.path().join("project");
    let out = temp.path().join("out");
    fs::create_dir(&project).unwrap();
    let records = vec![
        json!({"type":"session_meta", "payload":{"history_mode":"paginated"}}),
        json!({"type":"turn_context", "payload":{"model":"source-test-model"}}),
        json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text", "text":"discarded original objective"}]}}),
        json!({"type":"compacted", "payload":{"window_number":1, "replacement_history":[{"type":"message", "role":"user", "content":[{"type":"input_text", "text":"Current objective: preserve tools"}]}]}}),
        json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text", "text":"discarded late objective"}]}}),
        json!({"type":"event_msg", "payload":{"type":"thread_rolled_back", "num_turns":1}}),
        json!({"type":"response_item", "payload":{"type":"function_call", "call_id":"call_1", "name":"exec_command", "arguments":"{\"cmd\":\"cargo test\"}"}}),
        json!({"type":"response_item", "payload":{"type":"function_call_output", "call_id":"call_1", "output":"Tests passed"}}),
        json!({"type":"response_item", "payload":{"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"Validation complete"}]}}),
    ];
    fs::write(
        &session,
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_agent-airlift"))
        .args([
            "migrate",
            "--source",
            "codex",
            "--targets",
            "claude-code,codex,kiro",
            "--provider-health",
            "none",
        ])
        .arg("--session")
        .arg(&session)
        .arg("--project")
        .arg(&project)
        .arg("--out")
        .arg(&out)
        .arg("--native-home")
        .arg(temp.path().join("home"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    for path in [
        "exports/HANDOFF.md",
        "exports/AGENTS.md",
        "exports/.kiro/specs/agent-airlift-handoff/requirements.md",
    ] {
        let text = fs::read_to_string(out.join(path)).unwrap();
        assert!(
            text.contains("Current objective: preserve tools"),
            "{path}: {text}"
        );
        assert!(
            !text.contains("discarded original objective"),
            "{path}: {text}"
        );
        assert!(!text.contains("discarded late objective"), "{path}: {text}");
    }
    let canonical = read_json(&out.join("normalized/canonical-session.json"));
    assert!(canonical
        .to_string()
        .contains("discarded original objective"));
    assert!(canonical.to_string().contains("discarded late objective"));
    let replay = read_jsonl(&out.join("replay/agent-airlift.session.jsonl"));
    assert!(replay
        .iter()
        .filter(|r| r["canonical"]["content"]
            .as_str()
            .unwrap_or("")
            .starts_with("discarded"))
        .all(|r| r["replayable"] == false));
    let native_path = fs::read_dir(out.join("exports/native/claude-code"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let native = read_jsonl(&native_path);
    let blocks: Vec<&Value> = native
        .iter()
        .filter_map(|r| r["message"]["content"].as_array())
        .flatten()
        .collect();
    assert!(blocks
        .iter()
        .any(|b| b["type"] == "tool_use" && b["input"]["cmd"] == "cargo test"));
    assert!(blocks
        .iter()
        .any(|b| b["type"] == "tool_result" && b.to_string().contains("Tests passed")));
    assert!(native
        .iter()
        .any(|r| r["message"]["model"] == "source-test-model"));
    assert_eq!(read_json(&out.join("audit/ci-gate.json"))["passed"], true);
}

#[test]
fn handoff_handles_multibyte_text_at_preview_boundary() {
    let temp = tempfile::tempdir().unwrap();
    let session = temp.path().join("unicode.jsonl");
    let project = temp.path().join("project");
    fs::create_dir(&project).unwrap();
    let text = format!("{}é完了", "x".repeat(199));
    fs::write(
        &session,
        serde_json::json!({"role":"user", "content":text}).to_string(),
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_agent-airlift"))
        .args([
            "migrate",
            "--source",
            "flat",
            "--targets",
            "claude-code",
            "--provider-health",
            "none",
        ])
        .arg("--session")
        .arg(&session)
        .arg("--project")
        .arg(&project)
        .arg("--out")
        .arg(temp.path().join("out"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn migrate_history_fixture(root: &std::path::Path, records: &[Value]) -> std::process::Output {
    let session = root.join("session.jsonl");
    let project = root.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        &session,
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_agent-airlift"))
        .args([
            "migrate",
            "--source",
            "codex",
            "--targets",
            "codex,claude-code,kiro,opencode",
            "--provider-health",
            "none",
            "--native-install",
        ])
        .arg("--session")
        .arg(session)
        .arg("--project")
        .arg(project)
        .arg("--out")
        .arg(root.join("out"))
        .arg("--native-home")
        .arg(root.join("home"))
        .output()
        .unwrap()
}

#[test]
fn rolled_back_compaction_cannot_contribute_handoff_commands_or_errors() {
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let records = [
        json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text", "text":"Keep this request"}]}}),
        json!({"type":"response_item", "payload":{"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"Kept answer"}]}}),
        json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text", "text":"Undo this request"}]}}),
        json!({"type":"compacted", "payload":{"message":"cargo run -- obsolete-task\nerror from discarded request\nDECISION(obsolete): discard this choice"}}),
        json!({"type":"event_msg", "payload":{"type":"thread_rolled_back", "num_turns":1}}),
        json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text", "text":"Continue the kept request"}]}}),
    ];
    let result = migrate_history_fixture(temp.path(), &records);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let out = temp.path().join("out");
    for path in [
        "exports/HANDOFF.md",
        "exports/AGENTS.md",
        "exports/.kiro/specs/agent-airlift-handoff/design.md",
    ] {
        let text = fs::read_to_string(out.join(path)).unwrap();
        for discarded in [
            "obsolete-task",
            "error from discarded request",
            "discard this choice",
        ] {
            assert!(
                !text.contains(discarded),
                "{path} contains {discarded}: {text}"
            );
        }
    }
    assert!(read_json(&out.join("normalized/canonical-session.json"))
        .to_string()
        .contains("obsolete-task"));
}

fn assert_context_only_history(role: &str) {
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let context = format!(
        "Only remaining context for the next agent. {} Preserve the final constraint.",
        "Continue carefully. ".repeat(30)
    );
    let compacted = if role == "summary" {
        json!({"type":"compacted", "payload":{"message":context}})
    } else {
        json!({"type":"compacted", "payload":{"replacement_history":[{"type":"message", "role":role, "content":[{"type":"input_text", "text":context}]}]}})
    };
    let records = [
        json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text", "text":"Superseded request"}]}}),
        compacted,
    ];
    let result = migrate_history_fixture(temp.path(), &records);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let out = temp.path().join("out");
    let replay = read_jsonl(&out.join("replay/agent-airlift.session.jsonl"));
    let active: Vec<_> = replay
        .iter()
        .filter(|row| row["replayable"] == true)
        .collect();
    assert_eq!(active.len(), 1, "{replay:?}");
    assert_eq!(active[0]["canonical"]["role"], role);
    assert_eq!(active[0]["canonical"]["content"], context);
    for path in [
        "exports/HANDOFF.md",
        "exports/AGENTS.md",
        "exports/.kiro/specs/agent-airlift-handoff/design.md",
    ] {
        let text = fs::read_to_string(out.join(path)).unwrap();
        assert!(
            text.contains(&context),
            "{path} omits full surviving context: {text}"
        );
        assert!(!text.contains("Superseded request"), "{path}: {text}");
        assert!(!text.contains("No user turns found"), "{path}: {text}");
    }
}

#[test]
fn plaintext_compaction_summary_is_replayable_and_preserved_in_handoffs() {
    assert_context_only_history("summary");
}

#[test]
fn active_developer_context_is_replayable_and_preserved_in_handoffs() {
    assert_context_only_history("developer");
}

#[test]
fn fully_rolled_back_history_exports_an_archive_without_native_sessions() {
    use serde_json::json;
    for stale in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("out");
        if stale {
            for target in ["codex", "claude-code"] {
                let dir = out.join("exports/native").join(target);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("old.jsonl"), "Old export from an earlier run\n").unwrap();
            }
        }
        let result = migrate_history_fixture(
            temp.path(),
            &[
                json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text", "text":"Undo the only request"}]}}),
                json!({"type":"event_msg", "payload":{"type":"thread_rolled_back", "num_turns":1}}),
            ],
        );
        assert!(
            result.status.success(),
            "stale={stale}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let gate = read_json(&out.join("audit/ci-gate.json"));
        assert_eq!(gate["passed"], true);
        assert_eq!(gate["native_exports_generated"], 0);
        assert_eq!(
            gate["native_exports"],
            json!({"codex":null, "claude-code":null})
        );
        assert!(!temp.path().join("home/.codex").exists());
        assert!(!temp.path().join("home/.claude").exists());
        assert!(read_jsonl(&out.join("replay/agent-airlift.session.jsonl"))
            .iter()
            .all(|r| r["replayable"] == false));
        assert!(read_json(&out.join("normalized/canonical-session.json"))
            .to_string()
            .contains("Undo the only request"));
        for target in ["codex", "claude-code"] {
            let dir = out.join("exports/native").join(target);
            if stale {
                assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
                assert_eq!(
                    fs::read_to_string(dir.join("old.jsonl")).unwrap(),
                    "Old export from an earlier run\n"
                );
            } else {
                assert!(!dir.exists());
            }
        }
    }
}
