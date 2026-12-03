use crate::canonical::CanonicalTurn;
use anyhow::ensure;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

pub(super) struct Transcript<'a> {
    pub turns: Vec<Turn<'a>>,
    pub calls: Vec<Call<'a>>,
    pub source_turn_count: usize,
}

pub(super) struct Turn<'a> {
    pub source: &'a CanonicalTurn,
    pub blocks: Vec<Block<'a>>,
}

pub(super) enum Block<'a> {
    Content(&'a Value),
    Call(usize),
    UnpairedOutput(&'a Value, &'static str),
}

pub(super) struct Call<'a> {
    pub source: &'a CanonicalTurn,
    pub original: &'a Value,
    pub id: String,
    pub name: String,
    pub output: Option<Output<'a>>,
}

pub(super) struct Output<'a> {
    pub source: &'a CanonicalTurn,
    pub original: &'a Value,
}

#[derive(Clone, Copy, PartialEq)]
enum SourceBlock<'a> {
    Content(&'a Value),
    Call(&'a Value),
    Output(&'a Value),
}

pub(super) fn transcript(turns: &[CanonicalTurn]) -> Transcript<'_> {
    let mut transcript = Transcript {
        turns: Vec::new(),
        calls: Vec::new(),
        source_turn_count: 0,
    };
    let mut pending: HashMap<&str, VecDeque<usize>> = HashMap::new();
    let mut used_ids = HashSet::new();
    let mut used_names = HashSet::new();
    let mut tool_names = HashMap::new();
    for source in turns.iter().filter(|turn| {
        matches!(
            turn.role.as_str(),
            "user" | "assistant" | "tool" | "summary" | "developer"
        ) && turn.metadata["airlift"].get("excluded_reason").is_none()
    }) {
        transcript.source_turn_count += 1;
        let mut blocks = Vec::new();
        for block in source_blocks(source) {
            match block {
                SourceBlock::Content(value) => blocks.push(Block::Content(value)),
                SourceBlock::Call(original) => {
                    let raw_id = string_field(original, &["call_id", "id"]);
                    let raw_name = string_field(original, &["name"]).unwrap_or("airlift_tool");
                    let index = transcript.calls.len();
                    if let Some(raw_id) = raw_id {
                        pending.entry(raw_id).or_default().push_back(index);
                    }
                    let name = tool_names
                        .entry(raw_name)
                        .or_insert_with(|| unique_identifier(raw_name, &mut used_names))
                        .clone();
                    transcript.calls.push(Call {
                        source,
                        original,
                        id: unique_identifier(raw_id.unwrap_or("toolu_airlift"), &mut used_ids),
                        name,
                        output: None,
                    });
                    blocks.push(Block::Call(index));
                }
                SourceBlock::Output(original) => {
                    let queue = string_field(original, &["tool_use_id", "call_id", "id"])
                        .and_then(|id| pending.get_mut(id));
                    match queue {
                        Some(queue) => match queue.pop_front() {
                            Some(index) => {
                                transcript.calls[index].output = Some(Output { source, original });
                            }
                            None => blocks.push(Block::UnpairedOutput(original, "additional")),
                        },
                        None => blocks.push(Block::UnpairedOutput(original, "orphan")),
                    }
                }
            }
        }
        // Codex stores parallel calls as consecutive response items. Preserve
        // that assistant batch unless an intervening turn or model change
        // separates its calls.
        let previous = transcript.turns.last_mut().filter(|previous| {
            source.role == "assistant"
                && source_model(source) == source_model(previous.source)
                && previous.source.role == "assistant"
                && previous
                    .blocks
                    .iter()
                    .any(|block| matches!(block, Block::Call(_)))
                && !blocks.is_empty()
                && blocks.iter().all(|block| matches!(block, Block::Call(_)))
                && source
                    .content_blocks
                    .as_array()
                    .is_some_and(|blocks| !blocks.is_empty())
        });
        match previous {
            Some(previous) => previous.blocks.append(&mut blocks),
            None => transcript.turns.push(Turn { source, blocks }),
        }
    }
    transcript
}

pub(super) fn source_model(turn: &CanonicalTurn) -> &str {
    string_field(&turn.metadata["airlift"], &["source_model"])
        .or_else(|| string_field(&turn.metadata["message_unmapped"], &["model"]))
        .unwrap_or("unknown")
}

pub(super) fn fallback_content(turn: &CanonicalTurn) -> Option<Value> {
    if turn.content.trim().is_empty() {
        return None;
    }
    if turn.role == "summary" {
        return Some(text_block(format!(
            "[Agent Airlift] Source compaction summary\n{}",
            turn.content
        )));
    }
    let has_blocks = turn
        .content_blocks
        .as_array()
        .is_some_and(|blocks| !blocks.is_empty());
    if has_blocks {
        return None;
    }
    if turn.role == "tool" {
        return (!turn
            .tool_results
            .as_array()
            .is_some_and(|results| !results.is_empty()))
        .then(|| {
            text_block(format!(
                "[Agent Airlift] orphan tool output\n{}",
                turn.content
            ))
        });
    }
    Some(text_block(&turn.content))
}

fn source_blocks(turn: &CanonicalTurn) -> Vec<SourceBlock<'_>> {
    fn list(value: &Value) -> &[Value] {
        value.as_array().map(Vec::as_slice).unwrap_or_default()
    }

    let content = if turn.role == "summary" && !turn.content.is_empty() {
        // Summary records can carry their source envelope as a raw block.
        // Their readable summary is replayed via fallback_content.
        &[]
    } else {
        list(&turn.content_blocks)
    };
    let mut blocks: Vec<_> = content
        .iter()
        .map(|block| match block["type"].as_str() {
            Some("tool_use" | "function_call" | "custom_tool_call" | "tool_search_call") => {
                SourceBlock::Call(block.get("tool").unwrap_or(block))
            }
            Some(
                "tool_result"
                | "function_call_output"
                | "custom_tool_call_output"
                | "tool_search_output",
            ) => SourceBlock::Output(block.get("result").unwrap_or(block)),
            _ => SourceBlock::Content(block),
        })
        .collect();

    // Canonical fields mirror content blocks. Consume one matching occurrence per
    // field entry, leaving repeated actual calls and results in the transcript.
    let mut claimed = vec![false; blocks.len()];
    let fields = list(&turn.tool_calls)
        .iter()
        .map(SourceBlock::Call)
        .chain(list(&turn.tool_results).iter().map(SourceBlock::Output));
    for field in fields {
        match blocks[..claimed.len()]
            .iter()
            .zip(&claimed)
            .position(|(block, used)| !used && *block == field)
        {
            Some(index) => claimed[index] = true,
            None => blocks.push(field),
        }
    }
    blocks
}

fn string_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value[*key].as_str().filter(|s| !s.is_empty()))
}

fn identifier_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn unique_identifier(raw: &str, used: &mut HashSet<String>) -> String {
    const MAX_LENGTH: usize = 64;
    let stem: String = raw
        .chars()
        .take(MAX_LENGTH)
        .map(|c| {
            if c.is_ascii() && identifier_char(c as u8) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut candidate = stem.clone();
    let mut sequence = 1;
    while !used.insert(candidate.clone()) {
        sequence += 1;
        let suffix = format!("_{sequence}");
        candidate = format!(
            "{}{suffix}",
            &stem[..stem.len().min(MAX_LENGTH - suffix.len())]
        );
    }
    candidate
}

pub(super) fn text_block(text: impl Into<String>) -> Value {
    json!({"type":"text", "text":text.into()})
}

const IMAGE_OMITTED: &str = "[Agent Airlift] Source image omitted. The native history supports valid inline JPEG, PNG, GIF, and WebP images in user messages and tool output.";

#[derive(Clone, Copy)]
pub(super) enum Images {
    Omit,
    Claude,
    Codex,
}

pub(super) fn content_block(block: &Value, images: Images) -> Option<Value> {
    let block = if block["type"] == "raw_content" {
        block.get("value").unwrap_or(block)
    } else {
        block
    };
    if let Some(text) = block.as_str() {
        return (!text.trim().is_empty()).then(|| text_block(text));
    }
    let kind = block["type"].as_str().unwrap_or("untyped");
    match kind {
        "image" | "input_image" | "output_image" => {
            Some(inline_image(block, images).unwrap_or_else(|| text_block(IMAGE_OMITTED)))
        }
        "thinking"
        | "redacted_thinking"
        | "reasoning"
        | "encrypted_reasoning"
        | "redacted_reasoning" => Some(text_block(
            "[Agent Airlift] Source reasoning is preserved in the canonical export.",
        )),
        "text" | "input_text" | "output_text" => block["text"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .map(text_block),
        _ => {
            let text = string_field(block, &["text", "refusal", "content", "message", "output"]);
            Some(text_block(match text {
                Some(text) => format!("[Agent Airlift] Source {kind} block\n{text}"),
                None => format!(
                    "[Agent Airlift] Source {kind} block preserved in the canonical export."
                ),
            }))
        }
    }
}

fn inline_image(block: &Value, images: Images) -> Option<Value> {
    if matches!(images, Images::Omit) {
        return None;
    }
    let (media_type, data) = match block["type"].as_str()? {
        "image" if block["source"]["type"] == "base64" => (
            block["source"]["media_type"].as_str()?,
            block["source"]["data"].as_str()?,
        ),
        "input_image" | "output_image" => block["image_url"]
            .as_str()?
            .strip_prefix("data:")?
            .split_once(";base64,")?,
        _ => return None,
    };
    if !matches!(
        media_type,
        "image/jpeg" | "image/png" | "image/gif" | "image/webp"
    ) {
        return None;
    }
    // The Claude Platform vision limits for one base64 image.
    const CLAUDE_MAX_ENCODED_BYTES: usize = 10_000_000;
    const CLAUDE_MAX_DIMENSION: u32 = 8_000;
    if matches!(images, Images::Claude) && data.len() > CLAUDE_MAX_ENCODED_BYTES {
        return None;
    }
    let bytes = decode_image_data(data)?;
    let (width, height) = image_dimensions(media_type, &bytes)?;
    (width > 0
        && height > 0
        && (!matches!(images, Images::Claude)
            || width.max(height) <= CLAUDE_MAX_DIMENSION))
        .then(|| {
        json!({"type":"image", "source":{"type":"base64", "media_type":media_type, "data":data}})
    })
}

fn base64_digit(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_image_data(data: &str) -> Option<Vec<u8>> {
    // Validate standard base64, including its final unused bits.
    let unpadded = data.trim_end_matches('=');
    let padding = data.len() - unpadded.len();
    if data.len() % 4 != 0 || padding > 2 {
        return None;
    }
    let mut bytes = Vec::with_capacity(data.len() / 4 * 3 - padding);
    let mut bits = 0;
    let mut word = 0u16;
    for digit in unpadded.bytes() {
        word = (word << 6) | u16::from(base64_digit(digit)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((word >> bits) as u8);
            word &= (1 << bits) - 1;
        }
    }
    (word == 0).then_some(bytes)
}

fn image_dimensions(media_type: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    match media_type {
        "image/png"
            if bytes.len() >= 33 && bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR") =>
        {
            Some((
                u32::from_be_bytes(bytes[16..20].try_into().ok()?),
                u32::from_be_bytes(bytes[20..24].try_into().ok()?),
            ))
        }
        "image/gif"
            if bytes.len() >= 13
                && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) =>
        {
            Some((
                u16::from_le_bytes(bytes[6..8].try_into().ok()?).into(),
                u16::from_le_bytes(bytes[8..10].try_into().ok()?).into(),
            ))
        }
        "image/jpeg" => jpeg_dimensions(bytes),
        "image/webp" => webp_dimensions(bytes),
        _ => None,
    }
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut rest = bytes.strip_prefix(b"\xff\xd8")?;
    loop {
        rest = rest.strip_prefix(b"\xff")?;
        while rest.first() == Some(&0xff) {
            rest = &rest[1..];
        }
        let (&marker, segment) = rest.split_first()?;
        // Frame dimensions are present before the first scan.
        if matches!(marker, 0xda | 0xd9 | 0x00) {
            return None;
        }
        if marker == 0x01 {
            rest = segment;
            continue;
        }
        let length = usize::from(u16::from_be_bytes(segment.get(..2)?.try_into().ok()?));
        if length < 2 {
            return None;
        }
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            let frame = segment.get(..length)?;
            let components = usize::from(*frame.get(7)?);
            if components == 0 || length != 8 + 3 * components {
                return None;
            }
            let height = u16::from_be_bytes(frame.get(3..5)?.try_into().ok()?);
            let width = u16::from_be_bytes(frame.get(5..7)?.try_into().ok()?);
            return Some((width.into(), height.into()));
        }
        rest = segment.get(length..)?;
    }
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12)? != b"WEBP" {
        return None;
    }
    let riff_length = usize::try_from(u32::from_le_bytes(bytes[4..8].try_into().ok()?)).ok()?;
    let picture = bytes.get(12..riff_length.checked_add(8)?)?;
    let chunk = usize::try_from(u32::from_le_bytes(picture.get(4..8)?.try_into().ok()?)).ok()?;
    let frame = picture.get(8..chunk.checked_add(8)?)?;
    match picture.get(..4)? {
        b"VP8 " if frame.get(3..6)? == b"\x9d\x01\x2a" => {
            let width = u16::from_le_bytes(frame.get(6..8)?.try_into().ok()?) & 0x3fff;
            let height = u16::from_le_bytes(frame.get(8..10)?.try_into().ok()?) & 0x3fff;
            Some((width.into(), height.into()))
        }
        b"VP8L" if frame.first() == Some(&0x2f) => {
            let dimensions = u32::from_le_bytes(frame.get(1..5)?.try_into().ok()?);
            Some(((dimensions & 0x3fff) + 1, ((dimensions >> 14) & 0x3fff) + 1))
        }
        b"VP8X" => {
            let width = u32::from_le_bytes([*frame.get(4)?, *frame.get(5)?, *frame.get(6)?, 0]);
            let height = u32::from_le_bytes([*frame.get(7)?, *frame.get(8)?, *frame.get(9)?, 0]);
            Some((width + 1, height + 1))
        }
        _ => None,
    }
}

pub(super) fn tool_input(original: &Value) -> Value {
    let Some(input) = original.get("input").or_else(|| original.get("arguments")) else {
        return json!({});
    };
    if let Some(text) = input.as_str() {
        if let Ok(object @ Value::Object(_)) = serde_json::from_str(text) {
            return object;
        }
    }
    if input.is_object() {
        input.clone()
    } else {
        json!({"source_input":input})
    }
}

fn output_content(output: &Value) -> &Value {
    output
        .get("content")
        .or_else(|| output.get("output"))
        .or_else(|| output.get("text"))
        .unwrap_or(&Value::Null)
}

pub(super) fn unpaired_output(output: &Value, kind: &str) -> Value {
    let id = string_field(output, &["tool_use_id", "call_id", "id"]).unwrap_or("unknown call");
    let body = output_content(output);
    let body = body
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| body.to_string());
    text_block(format!("[Agent Airlift] {kind} tool output ({id})\n{body}"))
}

pub(super) fn missing_output() -> &'static str {
    "[Agent Airlift] Source tool output missing from the transcript."
}

pub(super) fn native_output_content(output: &Value, images: Images) -> Value {
    let body = output_content(output);
    match body {
        Value::Array(blocks)
            if blocks
                .iter()
                .all(|block| block.is_string() || block["type"].is_string()) =>
        {
            let blocks: Vec<_> = blocks
                .iter()
                .filter_map(|block| content_block(block, images))
                .collect();
            if blocks.is_empty() {
                json!("")
            } else {
                Value::Array(blocks)
            }
        }
        Value::String(_) => body.clone(),
        Value::Null => json!(""),
        _ => json!(body.to_string()),
    }
}

fn tool_result(call: &Call<'_>) -> Value {
    let (content, is_error) = match &call.output {
        Some(output) => (
            native_output_content(output.original, Images::Claude),
            output.original["is_error"].as_bool().unwrap_or(false),
        ),
        None => (json!(missing_output()), true),
    };
    json!({"type":"tool_result", "tool_use_id":call.id, "content":content, "is_error":is_error})
}

pub(super) struct ClaudeMessage<'a> {
    pub source: &'a CanonicalTurn,
    pub role: &'static str,
    pub content: Vec<Value>,
}

pub(super) fn messages<'a>(transcript: &Transcript<'a>) -> Vec<ClaudeMessage<'a>> {
    let mut messages = Vec::new();
    for Turn { source, blocks } in &transcript.turns {
        let role = if source.role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        let mut content: Vec<_> = fallback_content(source).into_iter().collect();
        let mut calls = Vec::new();
        for block in blocks {
            match block {
                Block::Content(value) => {
                    let images = if role == "user" {
                        Images::Claude
                    } else {
                        Images::Omit
                    };
                    content.extend(content_block(value, images));
                }
                Block::UnpairedOutput(value, kind) => content.push(unpaired_output(value, kind)),
                Block::Call(index) => {
                    let call = &transcript.calls[*index];
                    calls.push(call);
                    if role == "assistant" {
                        content.push(claude_call(call));
                    }
                }
            }
        }

        if !content.is_empty() {
            if source.role == "developer" {
                content.insert(0, text_block("[Agent Airlift] Source developer context."));
            }
            push_message(&mut messages, source, role, content);
        }

        if !calls.is_empty() {
            if role != "assistant" {
                push_message(
                    &mut messages,
                    source,
                    "assistant",
                    calls.iter().map(|call| claude_call(call)).collect(),
                );
            }
            let output_source = calls
                .iter()
                .find_map(|call| call.output.as_ref().map(|output| output.source))
                .unwrap_or(source);
            push_message(
                &mut messages,
                output_source,
                "user",
                calls.iter().map(|call| tool_result(call)).collect(),
            );
        }
    }
    messages
}

fn claude_call(call: &Call<'_>) -> Value {
    json!({"type":"tool_use", "id":call.id, "name":call.name, "input":tool_input(call.original)})
}

fn push_message<'a>(
    messages: &mut Vec<ClaudeMessage<'a>>,
    source: &'a CanonicalTurn,
    role: &'static str,
    content: Vec<Value>,
) {
    if messages.is_empty() && role == "assistant" {
        messages.push(ClaudeMessage {
            source,
            role: "user",
            content: vec![text_block(
                "[Agent Airlift] The source transcript begins with an assistant message.",
            )],
        });
    }
    messages.push(ClaudeMessage {
        source,
        role,
        content,
    });
}

pub(super) fn validate_records(
    records: &[Value],
    session_id: &str,
    cwd: &str,
) -> anyhow::Result<()> {
    use uuid::Uuid;

    ensure!(
        records.first().is_some_and(|row| row["type"] == "user"),
        "Claude native history must start with a user message"
    );
    let mut parent = Value::Null;
    let mut uuids = HashSet::new();
    let mut call_ids = HashSet::new();
    let mut expected_results = Vec::new();
    for row in records {
        let uid = row["uuid"].as_str().and_then(|id| Uuid::parse_str(id).ok());
        ensure!(
            uid.is_some_and(|uid| uuids.insert(uid)),
            "Invalid or repeated Claude native message UUID"
        );
        ensure!(
            row.get("parentUuid") == Some(&parent),
            "Invalid Claude native parent UUID chain"
        );
        ensure!(
            row["sessionId"] == session_id && row["cwd"] == cwd,
            "Claude native message has a different session or cwd"
        );
        let role = row["type"].as_str().unwrap_or_default();
        let message = &row["message"];
        ensure!(
            matches!(role, "user" | "assistant") && message["role"] == role,
            "Invalid Claude native message role"
        );
        let content = message["content"]
            .as_array()
            .filter(|blocks| !blocks.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Empty Claude native message"))?;
        let result_count = expected_results.len();
        ensure!(
            result_count == 0 || (role == "user" && content.len() >= result_count),
            "Missing adjacent Claude native tool results"
        );
        for (block, id) in content.iter().zip(expected_results.drain(..)) {
            ensure!(
                block["type"] == "tool_result" && block["tool_use_id"] == id,
                "Invalid Claude native tool result order or ID"
            );
        }
        for block in &content[result_count..] {
            match block["type"].as_str() {
                Some("tool_use") => {
                    let id = block["id"]
                        .as_str()
                        .filter(|id| legal_identifier(id))
                        .ok_or_else(|| anyhow::anyhow!("Invalid Claude native tool ID"))?;
                    ensure!(
                        role == "assistant"
                            && call_ids.insert(id)
                            && block["name"].as_str().is_some_and(legal_identifier)
                            && block["input"].is_object(),
                        "Invalid Claude native tool call"
                    );
                    expected_results.push(id);
                }
                Some("text") => ensure!(
                    block["text"]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty()),
                    "Empty Claude native text block"
                ),
                Some("image") if role == "user" => {}
                _ => anyhow::bail!("Illegal Claude native content block"),
            }
        }
        parent = row["uuid"].clone();
    }
    ensure!(
        expected_results.is_empty(),
        "Missing final Claude native tool results"
    );
    Ok(())
}

fn legal_identifier(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(identifier_char)
}
