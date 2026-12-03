//! Writes resume-compatible native session files for Codex and Claude Code.
//!
//! Codex uses date buckets with the project path in `session_meta.cwd`. Claude
//! Code uses project buckets named by replacing non-ASCII-alphanumeric project
//! path characters with hyphens. Native export is independent of installation.

#[path = "claude_messages.rs"]
mod claude_messages;

use crate::canonical::CanonicalTurn;
use chrono::{DateTime, Utc};
use claude_messages::{Block, Call, ClaudeMessage, Images, Transcript};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const MIGRATION_TYPE: &str = "agent-airlift-migration";
const WRITER_VERSION: u32 = 4;

pub struct NativeWriteResult {
    pub path: PathBuf,
    pub export_path: PathBuf,
    pub session_id: String,
    pub resume_cmd: String,
    pub cd_hint: Option<String>,
}

struct Migration {
    source: String,
    cwd: String,
    digest: String,
    message_count: usize,
}

impl Migration {
    fn metadata(&self) -> Value {
        json!({
            "type": MIGRATION_TYPE,
            "originId": self.digest,
            "originSource": self.source,
            "originMessageCount": self.message_count,
            "originDigest": self.digest,
            "cwd": self.cwd,
            "writerVersion": WRITER_VERSION,
        })
    }

    fn matches(&self, metadata: &Value) -> bool {
        metadata["type"] == MIGRATION_TYPE
            && metadata["writerVersion"] == WRITER_VERSION
            && metadata["originSource"] == self.source
            && metadata["originDigest"] == self.digest
            && metadata["cwd"] == self.cwd
    }
}

/// Writes the native-format session for Codex or Claude Code.
pub fn install_native(
    target: &str,
    turns: &[CanonicalTurn],
    project_path: &Path,
    home: &Path,
    exports_dir: &Path,
    skip_install: bool,
) -> anyhow::Result<Option<NativeWriteResult>> {
    if !matches!(target, "codex" | "claude-code") {
        return Ok(None);
    }
    let transcript = claude_messages::transcript(turns);
    let Some(first) = transcript.turns.first() else {
        return Ok(None);
    };
    let ts = transcript
        .turns
        .iter()
        .find_map(|turn| DateTime::parse_from_rfc3339(&turn.source.timestamp).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(Utc::now);
    let migration = Migration {
        source: first.source.source.clone(),
        cwd: abs_project(project_path),
        digest: origin_digest(turns),
        message_count: transcript.source_turn_count,
    };
    if target == "codex" {
        install_codex(
            &transcript,
            &ts,
            &migration,
            home,
            exports_dir,
            skip_install,
        )
        .map(Some)
    } else {
        let messages = claude_messages::messages(&transcript);
        if messages.is_empty() {
            return Ok(None);
        }
        install_claude(&messages, &ts, &migration, home, exports_dir, skip_install).map(Some)
    }
}

fn install_codex(
    transcript: &Transcript<'_>,
    ts: &DateTime<Utc>,
    migration: &Migration,
    home: &Path,
    exports_dir: &Path,
    skip_install: bool,
) -> anyhow::Result<NativeWriteResult> {
    let session_id = new_id();
    let lines = codex_lines(transcript, &session_id, ts, migration);
    let filename = format!(
        "rollout-{}-{}.jsonl",
        ts.format("%Y-%m-%dT%H-%M-%S"),
        session_id
    );
    let export_copy = exports_dir.join("native/codex").join(&filename);
    write_lines(&export_copy, &lines)?;

    let mut written = export_copy.clone();
    if !skip_install {
        let base = home.join(".codex/sessions");
        written = match find_existing(&base, true, migration) {
            Some(existing) => existing,
            None => {
                let dir = base
                    .join(ts.format("%Y").to_string())
                    .join(ts.format("%m").to_string())
                    .join(ts.format("%d").to_string());
                let path = dir.join(&filename);
                write_lines(&path, &lines)?;
                path
            }
        };
    }

    let sid = codex_id_from_path(&written).unwrap_or(session_id);
    Ok(NativeWriteResult {
        resume_cmd: format!("codex resume {}", sid),
        session_id: sid,
        path: written,
        export_path: export_copy,
        cd_hint: None,
    })
}

fn codex_lines(
    transcript: &Transcript<'_>,
    session_id: &str,
    ts: &DateTime<Utc>,
    migration: &Migration,
) -> Vec<Value> {
    let iso = iso_timestamp(ts);
    let mut lines = vec![json!({
        "timestamp": iso,
        "type": "session_meta",
        "payload": {
            "id": session_id, "timestamp": iso, "cwd": migration.cwd,
            "originator": "agent-airlift", "cli_version": "agent-airlift",
            "source": "cli", "model_provider": "openai"
        }
    })];

    for turn in &transcript.turns {
        let source = turn.source;
        let timestamp = entry_ts(source, &iso);
        let assistant = source.role == "assistant";
        let images = if assistant {
            Images::Omit
        } else {
            Images::Codex
        };
        let mut blocks: Vec<_> = claude_messages::fallback_content(source)
            .map(|block| codex_content(block, assistant))
            .into_iter()
            .collect();
        let mut calls = Vec::new();
        for block in &turn.blocks {
            match block {
                Block::Content(value) => blocks.extend(
                    claude_messages::content_block(value, images)
                        .map(|block| codex_content(block, assistant)),
                ),
                Block::UnpairedOutput(value, kind) => blocks.push(codex_content(
                    claude_messages::unpaired_output(value, kind),
                    assistant,
                )),
                Block::Call(index) => calls.push(&transcript.calls[*index]),
            }
        }
        if !blocks.is_empty() {
            let role = match source.role.as_str() {
                "assistant" => "assistant",
                "developer" => "developer",
                _ => "user",
            };
            let mut payload = json!({"type": "message", "role": role, "content": blocks});
            if matches!(source.role.as_str(), "assistant" | "user") {
                let event_type = if assistant {
                    "agent_message"
                } else {
                    "user_message"
                };
                let text = blocks
                    .iter()
                    .filter_map(|block| block["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let mut event = json!({"type": event_type, "message": text});
                if assistant {
                    let phase = source.metadata["payload_unmapped"]["phase"]
                        .as_str()
                        .filter(|phase| matches!(*phase, "commentary" | "final_answer"))
                        .unwrap_or("final_answer");
                    event["phase"] = json!(phase);
                    payload["phase"] = json!(phase);
                }
                lines.push(json!({"timestamp": timestamp, "type": "event_msg", "payload": event}));
            }
            lines.push(codex_response(&timestamp, payload));
        }
        for call in &calls {
            lines.push(codex_response(
                &entry_ts(call.source, &iso),
                codex_call(call),
            ));
        }
        for call in &calls {
            let output_timestamp = call
                .output
                .as_ref()
                .map(|output| entry_ts(output.source, &iso))
                .unwrap_or_else(|| timestamp.clone());
            lines.push(codex_response(&output_timestamp, codex_tool_output(call)));
        }
    }
    lines.push(migration.metadata());
    lines
}

fn codex_content(block: Value, assistant: bool) -> Value {
    if block["type"] == "image" {
        let source = &block["source"];
        let media_type = source["media_type"].as_str().unwrap_or_default();
        let data = source["data"].as_str().unwrap_or_default();
        json!({"type":"input_image", "image_url":format!("data:{media_type};base64,{data}")})
    } else {
        let kind = if assistant {
            "output_text"
        } else {
            "input_text"
        };
        json!({"type":kind, "text":block["text"]})
    }
}

fn codex_response(timestamp: &str, payload: Value) -> Value {
    json!({"timestamp": timestamp, "type": "response_item", "payload": payload})
}

fn codex_call_type<'a>(call: &Call<'a>) -> &'a str {
    call.original["codex_type"]
        .as_str()
        .or_else(|| call.original["type"].as_str())
        .unwrap_or("function_call")
}

fn search_execution<'a>(call: &Call<'a>) -> &'a str {
    call.source.metadata["payload_unmapped"]["execution"]
        .as_str()
        .or_else(|| call.original["execution"].as_str())
        .unwrap_or("client")
}

fn codex_call(call: &Call<'_>) -> Value {
    let source = &call.source.metadata["payload_unmapped"];
    let input = claude_messages::tool_input(call.original);
    let mut payload = match codex_call_type(call) {
        "custom_tool_call" => {
            let input = source["input"]
                .as_str()
                .or_else(|| call.original["input"].as_str())
                .or_else(|| input["input"].as_str())
                .or_else(|| input["source_input"].as_str())
                .map(str::to_string)
                .unwrap_or_else(|| input.to_string());
            json!({"type":"custom_tool_call", "call_id":call.id, "name":call.codex_name, "input":input})
        }
        "tool_search_call" => {
            let mut item = source.as_object().cloned().unwrap_or_default();
            item.insert("type".into(), json!("tool_search_call"));
            item.insert("call_id".into(), json!(call.id));
            item.insert("execution".into(), json!(search_execution(call)));
            item.entry("arguments").or_insert(input);
            Value::Object(item)
        }
        _ => {
            let arguments = source["arguments"]
                .as_str()
                .or_else(|| call.original["arguments"].as_str())
                .map(str::to_string)
                .unwrap_or_else(|| input.to_string());
            json!({"type":"function_call", "call_id":call.id, "name":call.codex_name, "arguments":arguments})
        }
    };
    if matches!(
        payload["type"].as_str(),
        Some("function_call" | "custom_tool_call")
    ) {
        if let Some(namespace) = call.namespace {
            payload["namespace"] = json!(namespace);
        }
    }
    payload
}

fn codex_tool_output(call: &Call<'_>) -> Value {
    let result_type = match codex_call_type(call) {
        "custom_tool_call" => "custom_tool_call_output",
        "tool_search_call" => "tool_search_output",
        _ => "function_call_output",
    };
    if result_type == "tool_search_output" {
        let mut item = call
            .output
            .as_ref()
            .and_then(|output| {
                output.source.metadata["payload_unmapped"]
                    .as_object()
                    .cloned()
            })
            .unwrap_or_default();
        item.insert("type".into(), json!(result_type));
        item.insert("call_id".into(), json!(call.id));
        item.entry("execution")
            .or_insert_with(|| json!(search_execution(call)));
        item.entry("tools").or_insert_with(|| {
            call.output
                .as_ref()
                .and_then(|output| {
                    output.original["content"]
                        .as_array()
                        .or_else(|| output.original["tools"].as_array())
                })
                .map(|tools| json!(tools))
                .unwrap_or_else(|| json!([]))
        });
        item.entry("status").or_insert_with(|| match call.output {
            Some(_) => json!("completed"),
            None => json!("incomplete"),
        });
        return Value::Object(item);
    }
    let output = match &call.output {
        Some(output) => {
            match claude_messages::native_output_content(output.original, Images::Codex) {
                Value::Array(blocks) => Value::Array(
                    blocks
                        .into_iter()
                        .map(|block| codex_content(block, false))
                        .collect(),
                ),
                other => other,
            }
        }
        None => json!(claude_messages::missing_output()),
    };
    json!({"type":result_type, "call_id":call.id, "output":output})
}

/// Codex uses the rollout stem's UUID for the resume command.
fn codex_id_from_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let id = stem.get(stem.len().checked_sub(36)?..)?;
    Uuid::parse_str(id).ok().map(|id| id.to_string())
}

fn install_claude(
    messages: &[ClaudeMessage<'_>],
    ts: &DateTime<Utc>,
    migration: &Migration,
    home: &Path,
    exports_dir: &Path,
    skip_install: bool,
) -> anyhow::Result<NativeWriteResult> {
    let encoded: String = migration
        .cwd
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    let session_id = new_id();
    let lines = claude_lines(messages, &session_id, ts, migration)?;

    let filename = format!("{}.jsonl", session_id);
    let export_copy = exports_dir.join("native/claude-code").join(&filename);
    write_lines(&export_copy, &lines)?;

    let mut written = export_copy.clone();
    if !skip_install {
        let proj_dir = home.join(".claude/projects").join(&encoded);
        written = match find_existing(&proj_dir, false, migration) {
            Some(existing) => existing,
            None => {
                let path = proj_dir.join(&filename);
                write_lines(&path, &lines)?;
                path
            }
        };
    }

    let sid = written
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .unwrap_or(session_id);
    Ok(NativeWriteResult {
        resume_cmd: format!("claude --resume {}", sid),
        session_id: sid,
        path: written,
        export_path: export_copy,
        cd_hint: Some(migration.cwd.clone()),
    })
}

fn claude_lines(
    messages: &[ClaudeMessage<'_>],
    session_id: &str,
    ts: &DateTime<Utc>,
    migration: &Migration,
) -> anyhow::Result<Vec<Value>> {
    let iso = iso_timestamp(ts);
    let mut meta = migration.metadata();
    meta["replayRecordCount"] = json!(messages.len());
    let mut lines = vec![json!({
        "type": "progress", "sessionId": session_id, "timestamp": iso,
        "uuid": new_id(), "parentUuid": null, "cwd": migration.cwd,
        "isSidechain": false, "userType": "external", "data": meta
    })];
    let mut parent = None;
    for ClaudeMessage {
        source,
        role,
        content,
    } in messages
    {
        let uuid = new_id();
        let message = if *role == "assistant" {
            let stop_reason = if content.iter().any(|block| block["type"] == "tool_use") {
                "tool_use"
            } else {
                "end_turn"
            };
            json!({
                "id": format!("msg_{}", uuid.replace('-', "")), "type": "message",
                "role": role, "model": claude_messages::source_model(source),
                "content": content, "stop_reason": stop_reason,
                "stop_sequence": null, "usage": {
                    "input_tokens": 0, "output_tokens": 0,
                    "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0
                }
            })
        } else {
            json!({"role": role, "content": content})
        };
        lines.push(json!({
            "type": role, "sessionId": session_id, "timestamp": entry_ts(source, &iso),
            "uuid": uuid, "parentUuid": parent, "cwd": migration.cwd,
            "isSidechain": false, "userType": "external", "message": message
        }));
        parent = Some(uuid);
    }
    claude_messages::validate_records(&lines[1..], session_id, &migration.cwd)?;
    Ok(lines)
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

fn abs_project(project_path: &Path) -> String {
    std::fs::canonicalize(project_path)
        .or_else(|_| std::path::absolute(project_path))
        .unwrap_or_else(|_| project_path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn iso_timestamp(ts: &DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn entry_ts(turn: &CanonicalTurn, fallback: &str) -> String {
    if DateTime::parse_from_rfc3339(&turn.timestamp).is_ok() {
        turn.timestamp.clone()
    } else {
        fallback.to_string()
    }
}

/// SHA-256 over the canonical history; stable across runs for the same session.
fn origin_digest(turns: &[CanonicalTurn]) -> String {
    let mut hasher = Sha256::new();
    for turn in turns {
        hasher.update(serde_json::to_vec(turn).unwrap_or_default());
        hasher.update([0x1e]);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

fn write_lines(path: &Path, lines: &[Value]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let result = (|| -> anyhow::Result<()> {
        let mut writer = std::io::BufWriter::new(&mut file);
        for line in lines {
            serde_json::to_writer(&mut writer, line)?;
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
        Ok(())
    })();
    if result.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    result
}

fn find_existing(dir: &Path, codex: bool, migration: &Migration) -> Option<PathBuf> {
    let depth = if codex { usize::MAX } else { 1 };
    walkdir::WalkDir::new(dir)
        .max_depth(depth)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .find(|path| reusable(path, codex, migration))
}

fn reusable(path: &Path, codex: bool, migration: &Migration) -> bool {
    let Ok(file) = std::fs::read_to_string(path) else {
        return false;
    };
    let mut records = file.lines().map(serde_json::from_str::<Value>);
    let Some(Ok(first)) = records.next() else {
        return false;
    };
    if codex {
        return first["type"] == "session_meta"
            && first["payload"]["cwd"] == migration.cwd
            && first["payload"]["id"].as_str() == codex_id_from_path(path).as_deref()
            && records
                .map_while(Result::ok)
                .any(|row| migration.matches(&row));
    }

    let meta = &first["data"];
    let Some(session_id) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    if first["type"] != "progress" || first["sessionId"] != session_id || !migration.matches(meta) {
        return false;
    }
    let Some(count) = meta["replayRecordCount"]
        .as_u64()
        .and_then(|count| usize::try_from(count).ok())
    else {
        return false;
    };
    let replay: Vec<_> = records.take(count).map_while(Result::ok).collect();
    replay.len() == count
        && claude_messages::validate_records(&replay, session_id, &migration.cwd).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn turns() -> Vec<CanonicalTurn> {
        vec![
            CanonicalTurn {
                id: "u1".into(),
                role: "user".into(),
                content: "Add a slug generator".into(),
                timestamp: "2026-05-29T19:00:05Z".into(),
                source: "claude-code".into(),
                ..Default::default()
            },
            CanonicalTurn {
                id: "a1".into(),
                role: "assistant".into(),
                content: "Done. Decision: base62.".into(),
                timestamp: "2026-05-29T19:00:18Z".into(),
                source: "claude-code".into(),
                ..Default::default()
            },
        ]
    }

    fn read(p: &Path) -> Vec<Value> {
        std::fs::read_to_string(p)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn codex_native_is_resume_shaped() {
        let home = TempDir::new().unwrap();
        let exports = TempDir::new().unwrap();
        let res = install_native(
            "codex",
            &turns(),
            home.path(),
            home.path(),
            exports.path(),
            false,
        )
        .unwrap()
        .unwrap();

        // date-bucketed rollout file under ~/.codex/sessions, no colon in name
        let p = res.path.to_string_lossy();
        assert!(p.contains("/.codex/sessions/2026/05/29/"), "path: {}", p);
        let name = res.path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("rollout-2026-05-29T19-00-") && !name.contains(':'));
        assert_eq!(res.resume_cmd, format!("codex resume {}", res.session_id));

        let lines = read(&res.path);
        // line 1 is session_meta carrying cwd
        assert_eq!(lines[0]["type"], "session_meta");
        assert_eq!(
            lines[0]["payload"]["cwd"],
            home.path()
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .as_ref()
        );
        // assistant turn => agent_message + response_item
        assert!(lines
            .iter()
            .any(|l| l["payload"]["type"] == "agent_message"));
        assert!(lines.iter().any(|l| l["type"] == "response_item"));
        // trailing migration meta
        assert_eq!(lines.last().unwrap()["type"], "agent-airlift-migration");
        // export copy also written for the handoff bundle
        assert!(
            exports
                .path()
                .join("native/codex")
                .read_dir()
                .unwrap()
                .count()
                == 1
        );
    }

    #[test]
    fn claude_native_chains_parent_uuid() {
        let home = TempDir::new().unwrap();
        let exports = TempDir::new().unwrap();
        let res = install_native(
            "claude-code",
            &turns(),
            home.path(),
            home.path(),
            exports.path(),
            false,
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            res.path.parent().unwrap().parent().unwrap(),
            home.path().join(".claude/projects")
        );
        assert_eq!(
            res.cd_hint.as_deref(),
            Some(
                home.path()
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert!(res.resume_cmd.starts_with("claude --resume "));

        let lines = read(&res.path);
        assert_eq!(lines[0]["type"], "progress");
        assert_eq!(lines[0]["data"]["type"], "agent-airlift-migration");
        // parentUuid chain: first message null, second equals first's uuid
        assert!(lines[1]["parentUuid"].is_null());
        assert_eq!(lines[2]["parentUuid"], lines[1]["uuid"]);
        assert_eq!(lines[1]["type"], "user");
        assert_eq!(lines[2]["message"]["content"][0]["type"], "text");
    }

    #[test]
    fn dedup_does_not_write_twice() {
        let home = TempDir::new().unwrap();
        let exports = TempDir::new().unwrap();
        let a = install_native(
            "codex",
            &turns(),
            home.path(),
            home.path(),
            exports.path(),
            false,
        )
        .unwrap()
        .unwrap();
        let b = install_native(
            "codex",
            &turns(),
            home.path(),
            home.path(),
            exports.path(),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(a.path, b.path, "second run must reuse the existing session");
        assert_ne!(a.export_path, b.export_path);
        for export in [a.export_path, b.export_path] {
            assert!(export.starts_with(exports.path().join("native/codex")));
            assert!(export.is_file());
        }
        let count = walkdir::WalkDir::new(home.path().join(".codex/sessions"))
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn dedup_skips_unversioned_legacy_digest() {
        let home = TempDir::new().unwrap();
        let exports = TempDir::new().unwrap();
        let turns = turns();
        let existing_dir = home.path().join(".codex/sessions/2026/05/29");
        std::fs::create_dir_all(&existing_dir).unwrap();
        let existing = existing_dir
            .join("rollout-2026-05-29T19-00-00-11111111-1111-1111-1111-111111111111.jsonl");
        write_lines(
            &existing,
            &[
                json!({"type":"session_meta","payload":{
                    "id":"11111111-1111-1111-1111-111111111111","cwd":abs_project(home.path())
                }}),
                json!({"type": MIGRATION_TYPE, "originSource": "claude-code",
                       "originDigest": origin_digest(&turns),"cwd":abs_project(home.path())}),
            ],
        )
        .unwrap();

        let res = install_native(
            "codex",
            &turns,
            home.path(),
            home.path(),
            exports.path(),
            false,
        )
        .unwrap()
        .unwrap();
        assert_ne!(res.path, existing);
    }

    #[test]
    fn dedup_ignores_claude_session_with_a_broken_uuid_chain() {
        let home = TempDir::new().unwrap();
        let exports = TempDir::new().unwrap();
        let previous = install_native(
            "claude-code",
            &turns(),
            home.path(),
            home.path(),
            exports.path(),
            false,
        )
        .unwrap()
        .unwrap();
        let mut corrupt = read(&previous.path);
        corrupt[2]["parentUuid"] = Value::Null;
        let data = corrupt
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&previous.path, data).unwrap();

        let new = install_native(
            "claude-code",
            &turns(),
            home.path(),
            home.path(),
            exports.path(),
            false,
        )
        .unwrap()
        .unwrap();
        assert_ne!(new.path, previous.path);
        assert!(read(&previous.path)[2]["parentUuid"].is_null());
        let current = read(&new.path);
        assert_eq!(current[2]["parentUuid"], current[1]["uuid"]);
    }

    #[test]
    fn dedup_distinguishes_projects_that_share_a_native_directory() {
        let home = TempDir::new().unwrap();
        let exports = TempDir::new().unwrap();
        let first = home.path().join("project-one");
        let second = home.path().join("project_one");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        for target in ["codex", "claude-code"] {
            let a = install_native(target, &turns(), &first, home.path(), exports.path(), false)
                .unwrap()
                .unwrap();
            let b = install_native(
                target,
                &turns(),
                &second,
                home.path(),
                exports.path(),
                false,
            )
            .unwrap()
            .unwrap();
            assert_ne!(a.path, b.path, "{target} reused a session from another cwd");
            if target == "claude-code" {
                assert_eq!(a.path.parent(), b.path.parent());
            }
        }
    }

    #[test]
    fn native_writer_creates_private_files_and_refuses_to_overwrite() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("first.jsonl");
        write_lines(&path, &[json!({"message":"original"})]).unwrap();
        assert!(write_lines(&path, &[json!({"message":"replacement"})]).is_err());
        assert_eq!(read(&path), [json!({"message":"original"})]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn claude_native_encodes_project_and_populates_message_envelope() {
        let home = TempDir::new().unwrap();
        let project = home.path().join("alpha.beta_é gamma");
        std::fs::create_dir(&project).unwrap();
        let exports = TempDir::new().unwrap();
        let mut history = turns();
        history[1].metadata = json!({"airlift": {"source_model": "gpt-test"}});
        let result = install_native(
            "claude-code",
            &history,
            &project,
            home.path(),
            exports.path(),
            false,
        )
        .unwrap()
        .unwrap();
        assert!(result
            .path
            .parent()
            .unwrap()
            .to_string_lossy()
            .ends_with("-alpha-beta---gamma"));
        let records = read(&result.path);
        let cwd = project.canonicalize().unwrap();
        for record in &records[1..] {
            assert_eq!(record["cwd"], cwd.to_str().unwrap());
            assert_eq!(record["isSidechain"], false);
            assert_eq!(record["userType"], "external");
            assert_eq!(record["sessionId"], result.session_id);
            assert!(Uuid::parse_str(record["uuid"].as_str().unwrap()).is_ok());
        }
        let assistant = &records[2]["message"];
        assert!(assistant["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert_eq!(assistant["type"], "message");
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["model"], "gpt-test");
        assert_eq!(assistant["stop_reason"], "end_turn");
        assert!(assistant.get("stop_sequence").unwrap().is_null());
        assert_eq!(assistant["usage"]["input_tokens"], 0);
        assert_eq!(assistant["usage"]["output_tokens"], 0);
    }

    const IMAGE_DATA: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";

    fn tool_history() -> Vec<CanonicalTurn> {
        let mut history = turns();
        history[0].content_blocks = json!([
            {"type":"input_text", "text":history[0].content},
            {"type":"input_image", "image_url":format!("data:image/png;base64,{IMAGE_DATA}")},
            {"type":"input_image", "image_url":"https://example.invalid/image.png"},
            {"type":"input_image", "image_url":"data:image/png;base64,A==="},
            {"type":"new_block_kind", "text":"readable"}
        ]);
        let calls = json!([
            {"type":"tool_use", "id":"call/one", "name":"read/file", "input":{"path":"sample"}},
            {"type":"tool_use", "id":"call/two", "name":"custom", "input":"invalid JSON"},
            {"type":"tool_use", "id":"call/two", "name":"custom", "input":{}}
        ]);
        history[1].content_blocks = calls.clone();
        history[1].tool_calls = calls;
        let results = json!([
            {"type":"tool_result", "tool_use_id":"call/two", "content":"second"},
            {"type":"tool_result", "tool_use_id":"call/one", "content":"first"},
            {"type":"tool_result", "tool_use_id":"call/one", "content":"extra"},
            {"type":"tool_result", "tool_use_id":"other", "content":"orphan"}
        ]);
        history.push(CanonicalTurn {
            role: "tool".into(),
            content_blocks: results.clone(),
            tool_results: results,
            ..Default::default()
        });
        history.push(CanonicalTurn {
            role: "user".into(),
            content: "excluded history".into(),
            metadata: json!({"airlift":{"excluded_reason":"rollback"}}),
            ..Default::default()
        });
        history
    }

    #[test]
    fn claude_native_pairs_parallel_tool_results_and_preserves_unpaired_output() {
        let dir = TempDir::new().unwrap();
        let result = install_native(
            "claude-code",
            &tool_history(),
            dir.path(),
            dir.path(),
            dir.path(),
            true,
        )
        .unwrap()
        .unwrap();
        let records = read(&result.path);
        let calls: Vec<_> = records[2]["message"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["type"] == "tool_use")
            .collect();
        assert_eq!(calls.len(), 3, "canonical call mirrors appear only once");
        for call in &calls {
            let id = call["id"].as_str().unwrap();
            assert!(
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            );
            assert!(call["input"].is_object());
        }
        assert_eq!(calls[0]["name"], "read-file");
        assert_ne!(calls[1]["id"], calls[2]["id"]);
        assert!(calls[1]["input"].to_string().contains("invalid JSON"));
        assert_eq!(records[2]["message"]["stop_reason"], "tool_use");

        assert_eq!(records[3]["type"], "user");
        let paired = records[3]["message"]["content"].as_array().unwrap();
        assert_eq!(paired.len(), 3);
        for (call, result) in calls.iter().zip(paired) {
            assert_eq!(result["type"], "tool_result");
            assert_eq!(result["tool_use_id"], call["id"]);
        }
        assert_eq!(paired[0]["content"], "first");
        assert_eq!(paired[1]["content"], "second");
        assert_eq!(paired[2]["is_error"], true);
        assert!(paired[2]["content"].as_str().unwrap().contains("missing"));
        let artifact = std::fs::read_to_string(result.path).unwrap();
        assert!(artifact.contains("additional tool output") && artifact.contains("extra"));
        assert!(artifact.contains("orphan tool output") && artifact.contains("orphan"));
        assert!(!artifact.contains("excluded history"));
    }

    #[test]
    fn claude_native_converts_inline_images_and_labels_unsupported_blocks() {
        let dir = TempDir::new().unwrap();
        let result = install_native(
            "claude-code",
            &tool_history(),
            dir.path(),
            dir.path(),
            dir.path(),
            true,
        )
        .unwrap()
        .unwrap();
        let records = read(&result.path);
        let blocks = records[1]["message"]["content"].as_array().unwrap();
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(
            blocks[1]["source"],
            json!({"type":"base64", "media_type":"image/png", "data":IMAGE_DATA})
        );
        assert_eq!(
            blocks
                .iter()
                .filter(|block| block["type"] == "image")
                .count(),
            1
        );
        for block in &blocks[2..4] {
            assert!(block["text"].as_str().unwrap().contains("image omitted"));
        }
        assert!(blocks[4]["text"].as_str().unwrap().contains("readable"));
    }

    #[test]
    fn claude_native_omits_images_beyond_per_image_limits_or_missing_a_header() {
        const WIDE_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAH0EAAAABCAAAAACZyqz4AAAAHUlEQVR4nO3BAQEAAACAkP6v7ggKAAAAAAAAAKgBH0IAAWX13dsAAAAASUVORK5CYII=";
        const PNG_SIGNATURE: &str = "iVBORw0KGgo=";
        let dir = TempDir::new().unwrap();
        let mut oversized = IMAGE_DATA.trim_end_matches('=').to_string();
        oversized.push_str(&"A".repeat(10_000_004 - oversized.len()));
        let history = [CanonicalTurn {
            role: "user".into(),
            content_blocks: json!([IMAGE_DATA, WIDE_PNG, PNG_SIGNATURE, &oversized]
                .map(|data| json!({"type":"input_image", "image_url":format!("data:image/png;base64,{data}")}))),
            ..Default::default()
        }];
        let result = install_native(
            "claude-code",
            &history,
            dir.path(),
            dir.path(),
            dir.path(),
            true,
        )
        .unwrap()
        .unwrap();
        let native = read(&result.path);
        let content = native[1]["message"]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "image");
        assert_eq!(
            content[1]["type"], "text",
            "8001px image exceeded Claude's dimension limit"
        );
        assert_eq!(
            content[2]["type"], "text",
            "signature-only data was not an image"
        );
        assert_eq!(
            content[3]["type"], "text",
            "image exceeded Claude's encoded size limit"
        );
    }

    #[test]
    fn native_omits_header_valid_truncated_images_in_messages_and_tool_results() {
        const TRUNCATED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptV";
        let dir = TempDir::new().unwrap();
        let mut history = turns();
        history[0].content_blocks = json!([
            {"type":"input_image", "image_url":format!("data:image/png;base64,{TRUNCATED_PNG}")}
        ]);
        history[1].content_blocks = json!([
            {"type":"tool_use","id":"snapshot","name":"review_image","input":{}}
        ]);
        history.push(CanonicalTurn {
            role: "tool".into(),
            content_blocks: json!([{
                "type":"tool_result","tool_use_id":"snapshot",
                "content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":TRUNCATED_PNG}}]
            }]),
            ..Default::default()
        });
        let canonical_before = serde_json::to_value(&history).unwrap();
        for target in ["claude-code", "codex"] {
            let native = install_native(target, &history, dir.path(), dir.path(), dir.path(), true)
                .unwrap()
                .unwrap();
            let records = read(&native.path);
            let (user, result) = if target == "claude-code" {
                (
                    &records[1]["message"]["content"][0],
                    &records[3]["message"]["content"][0]["content"][0],
                )
            } else {
                let user = records
                    .iter()
                    .find(|row| row["payload"]["type"] == "message")
                    .unwrap();
                let result = records
                    .iter()
                    .find(|row| row["payload"]["type"] == "function_call_output")
                    .unwrap();
                (
                    &user["payload"]["content"][0],
                    &result["payload"]["output"][0],
                )
            };
            assert!(
                user["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("image omitted")),
                "{target} message retained a truncated image"
            );
            assert!(
                result["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("image omitted")),
                "{target} tool output retained a truncated image"
            );
        }
        assert_eq!(serde_json::to_value(&history).unwrap(), canonical_before);
    }

    #[test]
    fn claude_native_retains_text_inside_raw_content_without_blank_blocks() {
        let dir = TempDir::new().unwrap();
        let history = [CanonicalTurn {
            role: "user".into(),
            content_blocks: json!([
                {"type":"input_text","text":" \n\t "},
                {"type":"raw_content","value":{"type":"text","text":"  Keep exact source spacing.\n"}}
            ]),
            ..Default::default()
        }];
        let result = install_native(
            "claude-code",
            &history,
            dir.path(),
            dir.path(),
            dir.path(),
            true,
        )
        .unwrap()
        .unwrap();
        let records = read(&result.path);
        assert_eq!(
            records[1]["message"]["content"],
            json!([
                {"type":"text","text":"  Keep exact source spacing.\n"}
            ])
        );
    }

    #[test]
    fn codex_native_preserves_search_output_shape_when_canonical_metadata_is_absent() {
        let dir = TempDir::new().unwrap();
        let mut history = turns();
        history[1].content_blocks = json!([{"type":"tool_use","codex_type":"tool_search_call",
            "id":"find","name":"tool_search","input":{"query":"search"}}]);
        history.push(CanonicalTurn {
            role: "tool".into(),
            content_blocks: json!([{"type":"tool_result","tool_use_id":"find",
                "content":[{"type":"function","name":"sample","description":"a tool"}]}]),
            ..Default::default()
        });
        let result = install_native("codex", &history, dir.path(), dir.path(), dir.path(), true)
            .unwrap()
            .unwrap();
        let rows = read(&result.path);
        let call = rows
            .iter()
            .find(|row| row["payload"]["type"] == "tool_search_call")
            .unwrap();
        let output = rows
            .iter()
            .find(|row| row["payload"]["type"] == "tool_search_output")
            .unwrap();
        assert_eq!(call["payload"]["execution"], "client");
        assert_eq!(output["payload"]["execution"], "client");
        assert_eq!(output["payload"]["tools"][0]["name"], "sample");
    }

    #[test]
    fn claude_native_preserves_readable_tool_search_descriptors() {
        let dir = TempDir::new().unwrap();
        let mut history = turns();
        history[1].content_blocks = json!([{
            "type":"tool_use","codex_type":"tool_search_call",
            "id":"find","name":"tool_search","input":{"query":"lookup"}
        }]);
        let descriptors = json!([{
            "type":"function", "name":"look_up_foo", "description":"Find a particular foo",
            "parameters":{"type":"object","properties":{"key":{"type":"string"}}}
        }]);
        history.push(CanonicalTurn {
            role: "tool".into(),
            content_blocks: json!([{
                "type":"tool_result","codex_type":"tool_search_output",
                "tool_use_id":"find","content":descriptors
            }]),
            ..Default::default()
        });
        let native = install_native(
            "claude-code",
            &history,
            dir.path(),
            dir.path(),
            dir.path(),
            true,
        )
        .unwrap()
        .unwrap();
        let records = read(&native.path);
        let content = &records[3]["message"]["content"][0]["content"];
        let projected: Value = serde_json::from_str(
            content
                .as_str()
                .expect("search results should be readable descriptor JSON"),
        )
        .unwrap();
        assert_eq!(projected, descriptors);
    }

    #[test]
    fn native_preserves_tool_namespaces_without_qualified_name_collisions() {
        let dir = TempDir::new().unwrap();
        let mut history = turns();
        history[1].content_blocks = json!([{"type":"tool_use","codex_type":"function_call",
            "id":"workspace","name":"inspect","input":{}}]);
        history[1].metadata = json!({"payload_unmapped":{"namespace":"mcp__workspace"}});
        history.push(CanonicalTurn {
            role: "assistant".into(),
            content_blocks: json!([
                {"type":"tool_use","codex_type":"function_call","id":"other","namespace":"mcp__other","name":"inspect","input":{}},
                {"type":"tool_use","codex_type":"function_call","id":"unqualified","name":"mcp__workspace__inspect","input":{}},
                {"type":"tool_use","codex_type":"function_call","id":"repeat","namespace":"mcp__workspace","name":"inspect","input":{}}
            ]),
            ..Default::default()
        });
        let codex = install_native("codex", &history, dir.path(), dir.path(), dir.path(), true)
            .unwrap()
            .unwrap();
        let codex_rows = read(&codex.path);
        let calls: Vec<_> = codex_rows
            .iter()
            .map(|row| &row["payload"])
            .filter(|item| item["type"] == "function_call")
            .collect();
        assert_eq!(calls[0]["namespace"], "mcp__workspace");
        assert_eq!(calls[0]["name"], "inspect");
        assert_eq!(calls[1]["namespace"], "mcp__other");
        assert_eq!(calls[1]["name"], "inspect");
        assert!(calls[2].get("namespace").is_none());
        assert_eq!(calls[2]["name"], "mcp__workspace__inspect");
        let claude = install_native(
            "claude-code",
            &history,
            dir.path(),
            dir.path(),
            dir.path(),
            true,
        )
        .unwrap()
        .unwrap();
        let claude_rows = read(&claude.path);
        let names: Vec<_> = claude_rows[2]["message"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block["name"].as_str().unwrap())
            .collect();
        assert_eq!(names[0], "mcp__workspace__inspect");
        assert_eq!(names[1], "mcp__other__inspect");
        assert_ne!(names[0], names[2]);
        assert_eq!(names[0], names[3]);
    }

    #[test]
    fn claude_native_user_root_handles_initial_assistant() {
        let dir = TempDir::new().unwrap();
        let result = install_native(
            "claude-code",
            &turns()[1..],
            dir.path(),
            dir.path(),
            dir.path(),
            true,
        )
        .unwrap()
        .unwrap();
        let records = read(&result.path);
        assert_eq!(records[1]["type"], "user");
        assert_eq!(records[2]["type"], "assistant");
    }

    #[test]
    fn native_preserves_active_compaction_summary_context() {
        let dir = TempDir::new().unwrap();
        let history = [CanonicalTurn {
            role: "summary".into(),
            content: "Decision from the earlier history.".into(),
            ..Default::default()
        }];
        for target in ["claude-code", "codex"] {
            let result = install_native(target, &history, dir.path(), dir.path(), dir.path(), true)
                .unwrap()
                .unwrap();
            let records = read(&result.path);
            let block = if target == "claude-code" {
                &records[1]["message"]["content"][0]
            } else {
                let row = records
                    .iter()
                    .find(|row| row["type"] == "response_item")
                    .unwrap();
                &row["payload"]["content"][0]
            };
            let content = block["text"].as_str().unwrap();
            assert!(content.contains("compaction summary"));
            assert!(content.contains("Decision from the earlier history."));
        }
    }

    #[test]
    fn claude_native_groups_consecutive_codex_calls_into_one_result_batch() {
        let dir = TempDir::new().unwrap();
        let mut history = turns();
        history[1].content_blocks =
            json!([{"type":"tool_use","id":"first","name":"read","input":{}}]);
        history.push(CanonicalTurn {
            role: "assistant".into(),
            content_blocks: json!([{"type":"tool_use","id":"second","name":"read","input":{}}]),
            ..Default::default()
        });
        history.push(CanonicalTurn {
            role: "tool".into(),
            content_blocks: json!([
                {"type":"tool_result","tool_use_id":"first","content":"one"},
                {"type":"tool_result","tool_use_id":"second","content":"two"}
            ]),
            ..Default::default()
        });
        let native = install_native(
            "claude-code",
            &history,
            dir.path(),
            dir.path(),
            dir.path(),
            true,
        )
        .unwrap()
        .unwrap();
        let records = read(&native.path);
        assert_eq!(records.len(), 4);
        assert_eq!(records[2]["message"]["content"][0]["id"], "first");
        assert_eq!(records[2]["message"]["content"][1]["id"], "second");
        assert_eq!(records[3]["message"]["content"][0]["tool_use_id"], "first");
        assert_eq!(records[3]["message"]["content"][1]["tool_use_id"], "second");
    }

    #[test]
    fn codex_native_preserves_user_response_items_images_and_tools() {
        let dir = TempDir::new().unwrap();
        let result = install_native(
            "codex",
            &tool_history(),
            dir.path(),
            dir.path(),
            dir.path(),
            true,
        )
        .unwrap()
        .unwrap();
        let records = read(&result.path);
        let items: Vec<_> = records
            .iter()
            .filter(|row| row["type"] == "response_item")
            .map(|row| &row["payload"])
            .collect();
        let user = items
            .iter()
            .find(|item| item["type"] == "message" && item["role"] == "user")
            .unwrap();
        assert_eq!(user["content"][1]["type"], "input_image");
        assert_eq!(
            user["content"][1]["image_url"],
            format!("data:image/png;base64,{IMAGE_DATA}")
        );
        let calls: Vec<_> = items
            .iter()
            .filter(|item| item["type"] == "function_call")
            .collect();
        assert_eq!(calls.len(), 3);
        let output = items
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["output"] == "first")
            .unwrap();
        assert_eq!(output["call_id"], calls[0]["call_id"]);
        assert!(!std::fs::read_to_string(result.path)
            .unwrap()
            .contains("excluded history"));
    }

    #[test]
    fn native_preserves_custom_tool_input_and_tool_output_image() {
        let dir = TempDir::new().unwrap();
        let mut history = turns();
        history[1].content_blocks = json!([{
            "type":"tool_use","codex_type":"custom_tool_call","id":"edit",
            "name":"edit_file","input":{"input":"custom tool text"}
        }]);
        history[1].metadata = json!({"message_unmapped":{"model":"claude-test"}});
        history.push(CanonicalTurn {
            role: "tool".into(),
            content_blocks: json!([{
                "type":"tool_result","tool_use_id":"edit","is_error":true,
                "content":[
                    {"type":"text","text":"image of the output"},
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":IMAGE_DATA}}
                ]
            }]),
            ..Default::default()
        });
        let claude = install_native(
            "claude-code",
            &history,
            dir.path(),
            dir.path(),
            dir.path(),
            true,
        )
        .unwrap()
        .unwrap();
        let records = read(&claude.path);
        assert_eq!(records[2]["message"]["model"], "claude-test");
        let call = &records[2]["message"]["content"][0];
        assert_eq!(call["input"]["input"], "custom tool text");
        let result = &records[3]["message"]["content"][0];
        assert_eq!(result["is_error"], true);
        assert_eq!(result["content"][1]["source"]["data"], IMAGE_DATA);

        let codex = install_native("codex", &history, dir.path(), dir.path(), dir.path(), true)
            .unwrap()
            .unwrap();
        let records = read(&codex.path);
        let custom = records
            .iter()
            .find(|row| row["payload"]["type"] == "custom_tool_call")
            .unwrap();
        assert_eq!(custom["payload"]["input"], "custom tool text");
        let result = records
            .iter()
            .find(|row| row["payload"]["type"] == "custom_tool_call_output")
            .unwrap();
        assert_eq!(result["payload"]["call_id"], custom["payload"]["call_id"]);
        assert_eq!(result["payload"]["output"][1]["type"], "input_image");
    }

    #[test]
    fn skip_install_writes_export_only() {
        let home = TempDir::new().unwrap();
        let exports = TempDir::new().unwrap();
        let res = install_native(
            "codex",
            &turns(),
            home.path(),
            home.path(),
            exports.path(),
            true,
        )
        .unwrap()
        .unwrap();
        assert!(res.path.starts_with(exports.path()));
        assert!(
            !home.path().join(".codex").exists(),
            "must not touch real store when skipping"
        );
    }

    #[test]
    fn other_targets_are_ignored() {
        let home = TempDir::new().unwrap();
        let exports = TempDir::new().unwrap();
        assert!(install_native(
            "kiro",
            &turns(),
            home.path(),
            home.path(),
            exports.path(),
            false
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn origin_digest_includes_structured_canonical_fields() {
        let mut first = turns();
        let mut second = turns();
        first[1].tool_results = json!([{"content": "first"}]);
        second[1].tool_results = json!([{"content": "second"}]);

        assert_ne!(origin_digest(&first), origin_digest(&second));
    }
}
