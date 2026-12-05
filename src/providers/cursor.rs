//! Native Cursor CLI provider (`agent.v1.AgentService`).
//!
//! Talks to Cursor's `api2.cursor.sh` backend using the **Connect** streaming
//! protocol (`connectrpc.com`): a POST to `/agent.v1.AgentService/Run` whose
//! request and response bodies are sequences of *enveloped* Protocol Buffers
//! frames — `[flag: u8][length: u32 big-endian][payload]` — under
//! `content-type: application/connect+proto`.
//!
//! The message shapes and field numbers were extracted from the generated
//! `agent.proto` descriptor shipped by the two open-source reference proxies
//! (`ephraimduncan/opencode-cursor` and `ndraiman/pi-cursor-provider`), which
//! reimplement the same protocol the official Cursor CLI speaks.
//!
//! ## Transport caveat (important)
//!
//! Cursor's official CLI drives this endpoint over **HTTP/2** (it even sends
//! `te: trailers`). Pi's HTTP client is HTTP/1.1-only. The Connect *streaming*
//! protocol is deliberately specified to work over HTTP/1.1 as well — unlike
//! gRPC, it does not depend on HTTP trailers, because the terminal metadata
//! rides in a final end-of-stream frame (flag bit `0x02`) instead. This
//! provider therefore issues the Connect request over the available HTTP/1.1
//! transport. Whether Cursor's servers accept an HTTP/1.1 Connect request is
//! **not verified here** (it requires live Cursor credentials); a rejection
//! surfaces as an ordinary HTTP error from [`Provider::stream`].
//!
//! ## Scope
//!
//! Pi streams text, thinking and token usage. It replays prior turns in the
//! next user message and translates prompt-based tool calls locally. The
//! native checkpoint/blob (`KvClientMessage`) and tool (`ExecServerMessage`)
//! round-trips require a separate stateful protocol.

use crate::error::{Error, Result};
use crate::http::client::Client;
use crate::model::{
    AssistantMessage, ContentBlock, Message, StopReason, TextContent, ThinkingContent, Usage,
    UserContent,
};
use crate::provider::{Context, Provider, StreamEvent, StreamOptions};
use async_trait::async_trait;
use chrono::Utc;
use futures::stream::{self, Stream, StreamExt};
use std::collections::VecDeque;
use std::pin::Pin;
use uuid::Uuid;

mod connect;
mod stream_limits;
#[cfg(test)]
mod wire_tests;

/// Default Cursor Connect endpoint (full RPC path).
pub const CURSOR_API_URL: &str = "https://api2.cursor.sh/agent.v1.AgentService/Run";

/// Client-version marker the Cursor backend expects. Mirrors the value used by
/// the reference proxies; Cursor gates some behaviour on the `x-cursor-client-*`
/// markers rather than requiring an obfuscated checksum header.
const CURSOR_CLIENT_VERSION: &str = "cli-2026.01.09-231024f";

/// The `api` identifier reported for streamed events / session logs.
const CURSOR_API_NAME: &str = "cursor-agent";
/// Error bodies are diagnostic control data, not generated model output.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Admission limits apply before flattening a transcript, cloning schemas, or
/// allocating nested protobuf messages. The wire limit also includes JSON
/// escaping and every protobuf envelope, not just the original prompt text.
/// The five-byte Connect frame prefix is additional to this protobuf limit.
const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_REQUEST_ITEMS: usize = 16_384;
const MAX_REQUEST_JSON_DEPTH: usize = 64;

fn request_limit_error() -> Error {
    Error::provider(
        "cursor",
        "PI_CURSOR_REQUEST_LIMIT: request exceeds Cursor's local byte, item, or nesting limit; compact the conversation or reduce tool schemas before retrying",
    )
}

#[derive(Default)]
struct RequestBudget {
    bytes: usize,
    items: usize,
}

impl RequestBudget {
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(request_limit_error)?;
        if self.bytes > MAX_REQUEST_BYTES {
            return Err(request_limit_error());
        }
        Ok(())
    }

    fn item(&mut self) -> Result<()> {
        self.items = self.items.checked_add(1).ok_or_else(request_limit_error)?;
        if self.items > MAX_REQUEST_ITEMS {
            return Err(request_limit_error());
        }
        Ok(())
    }

    fn json(&mut self, value: &serde_json::Value, depth: usize) -> Result<()> {
        if depth > MAX_REQUEST_JSON_DEPTH {
            return Err(request_limit_error());
        }
        self.item()?;
        match value {
            serde_json::Value::String(text) => self.charge(text.len()),
            serde_json::Value::Array(values) => {
                self.charge(values.len().saturating_add(2))?;
                for value in values {
                    self.json(value, depth + 1)?;
                }
                Ok(())
            }
            serde_json::Value::Object(values) => {
                self.charge(values.len().saturating_add(2))?;
                for (key, value) in values {
                    self.charge(key.len())?;
                    self.json(value, depth + 1)?;
                }
                Ok(())
            }
            serde_json::Value::Number(number) => self.charge(number.to_string().len()),
            serde_json::Value::Bool(_) | serde_json::Value::Null => self.charge(5),
        }
    }

    fn block(&mut self, block: &ContentBlock, user: bool) -> Result<()> {
        self.item()?;
        self.charge(1)?; // text block separators
        match block {
            ContentBlock::Text(text) => self.charge(text.text.len()),
            ContentBlock::ToolCall(call) if !user => {
                self.charge(call.id.len())?;
                self.charge(call.name.len())?;
                self.json(&call.arguments, 0)
            }
            ContentBlock::Media(media) if user => {
                // The placeholder carries the MIME label and a sanitized
                // name, never the potentially huge media payload itself.
                self.charge(media.mime_type.len())?;
                self.charge(media.name.as_ref().map_or(0, String::len))?;
                self.charge(128)
            }
            _ => Ok(()),
        }
    }
}

fn validate_request_context(context: &Context<'_>) -> Result<()> {
    let mut budget = RequestBudget::default();
    budget.charge(context.system_prompt.as_deref().map_or(0, str::len))?;
    for message in context.messages.iter() {
        budget.item()?;
        match message {
            Message::User(user) => match &user.content {
                UserContent::Text(text) => budget.charge(text.len())?,
                UserContent::Blocks(blocks) => {
                    for block in blocks {
                        budget.block(block, true)?;
                    }
                }
            },
            Message::Assistant(assistant) => {
                for block in &assistant.content {
                    budget.block(block, false)?;
                }
            }
            Message::ToolResult(result) => {
                budget.charge(result.tool_call_id.len())?;
                budget.charge(result.tool_name.len())?;
                for block in &result.content {
                    budget.block(block, false)?;
                }
            }
            Message::Custom(custom) => budget.charge(custom.content.len())?,
        }
    }
    for tool in context.tools.iter() {
        budget.item()?;
        budget.charge(tool.name.len())?;
        budget.charge(tool.description.len())?;
        budget.json(&tool.parameters, 0)?;
    }
    // The common prompt-tool formatter serializes this same catalog. Admit
    // its escaped size without allocating a second copy of every schema.
    #[derive(serde::Serialize)]
    struct RequestTool<'a> {
        name: &'a str,
        description: &'a str,
        parameters: &'a serde_json::Value,
    }
    let catalog = context
        .tools
        .iter()
        .map(|tool| RequestTool {
            name: &tool.name,
            description: &tool.description,
            parameters: &tool.parameters,
        })
        .collect::<Vec<_>>();
    serde_json::to_writer(RequestJsonWriter::default(), &catalog).map_err(|_| request_limit_error())?;
    Ok(())
}

/// Refuse JSON expansion before extending the output allocation. Counting raw
/// text alone misses control characters which expand into six-byte escapes.
#[derive(Default)]
struct RequestJsonWriter {
    output: Option<Vec<u8>>,
    written: usize,
}

impl std::io::Write for RequestJsonWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_REQUEST_BYTES.saturating_sub(self.written) {
            return Err(std::io::Error::other("Cursor request JSON byte limit"));
        }
        self.written += bytes.len();
        if let Some(output) = &mut self.output {
            output.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn request_json(value: &impl serde::Serialize) -> Result<String> {
    let mut writer = RequestJsonWriter {
        output: Some(Vec::new()),
        written: 0,
    };
    serde_json::to_writer(&mut writer, value).map_err(|_| request_limit_error())?;
    String::from_utf8(writer.output.ok_or_else(request_limit_error)?).map_err(|_| request_limit_error())
}

// ============================================================================
// Minimal protobuf wire codec (proto3 subset)
// ============================================================================

/// A tiny hand-rolled Protocol Buffers reader/writer covering exactly the wire
/// features the Cursor `agent.v1` messages use: varints, length-delimited
/// fields (strings, bytes, nested messages) and the two fixed-width wire types
/// (so unknown fields can be skipped without corrupting the stream).
mod pb {
    /// Wire type: base-128 varint.
    const WIRE_VARINT: u64 = 0;
    /// Wire type: 64-bit fixed.
    const WIRE_I64: u64 = 1;
    /// Wire type: length-delimited.
    const WIRE_LEN: u64 = 2;
    /// Wire type: 32-bit fixed.
    const WIRE_I32: u64 = 5;

    /// Append a base-128 varint to `out`.
    #[allow(clippy::cast_possible_truncation)] // masked to 7 bits before the cast
    pub fn write_varint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn write_tag(out: &mut Vec<u8>, field: u32, wire: u64) {
        write_varint(out, (u64::from(field) << 3) | wire);
    }

    /// Write a length-delimited field (used for strings, bytes and nested
    /// messages).
    pub fn write_len_delim(out: &mut Vec<u8>, field: u32, data: &[u8]) {
        write_len_prefix(out, field, data.len());
        out.extend_from_slice(data);
    }

    pub fn write_len_prefix(out: &mut Vec<u8>, field: u32, len: usize) {
        write_tag(out, field, WIRE_LEN);
        write_varint(out, len as u64);
    }

    /// Write a UTF-8 string field.
    pub fn write_string(out: &mut Vec<u8>, field: u32, value: &str) {
        write_len_delim(out, field, value.as_bytes());
    }

    /// A single decoded field value. Length-delimited payloads borrow from the
    /// message buffer.
    #[derive(Clone, Copy)]
    pub enum Field<'a> {
        Varint(u64),
        Len(&'a [u8]),
        I64(u64),
        I32(u32),
    }

    /// A forward-only reader over one protobuf message body. Call `finish`
    /// after iteration to distinguish clean exhaustion from malformed input.
    pub struct Reader<'a> {
        buf: &'a [u8],
        pos: usize,
        failed: bool,
    }

    impl<'a> Reader<'a> {
        pub const fn new(buf: &'a [u8]) -> Self {
            Self {
                buf,
                pos: 0,
                failed: false,
            }
        }

        fn read_varint(&mut self) -> Option<u64> {
            let mut result: u64 = 0;
            let mut shift: u32 = 0;
            loop {
                let byte = *self.buf.get(self.pos)?;
                self.pos += 1;
                // Only one payload bit fits in the tenth byte. Without this
                // check, an overflowing varint silently wraps to a valid u64.
                if shift == 63 && byte > 1 {
                    return None;
                }
                result |= u64::from(byte & 0x7f) << shift;
                if byte & 0x80 == 0 {
                    return Some(result);
                }
                shift += 7;
                if shift >= 64 {
                    return None;
                }
            }
        }

        /// Return the next field, preserving any parse failure until `finish`.
        /// A failed reader cannot be resumed at an arbitrary byte boundary.
        pub fn next_field(&mut self) -> Option<(u32, Field<'a>)> {
            if self.failed || self.pos >= self.buf.len() {
                return None;
            }
            let field = self.read_field();
            if field.is_none() {
                self.failed = true;
            }
            field
        }

        pub fn finish(&self) -> super::Result<()> {
            if self.failed || self.pos != self.buf.len() {
                return Err(super::invalid_protobuf());
            }
            Ok(())
        }

        fn read_field(&mut self) -> Option<(u32, Field<'a>)> {
            let tag = self.read_varint()?;
            let field = u32::try_from(tag >> 3).ok()?;
            if field == 0 || field > 0x1fff_ffff {
                return None;
            }
            match tag & 0x7 {
                WIRE_VARINT => Some((field, Field::Varint(self.read_varint()?))),
                WIRE_LEN => {
                    let len = usize::try_from(self.read_varint()?).ok()?;
                    let end = self.pos.checked_add(len)?;
                    let slice = self.buf.get(self.pos..end)?;
                    self.pos = end;
                    Some((field, Field::Len(slice)))
                }
                WIRE_I64 => {
                    let end = self.pos.checked_add(8)?;
                    let bytes = self.buf.get(self.pos..end)?;
                    self.pos = end;
                    Some((
                        field,
                        Field::I64(u64::from_le_bytes(bytes.try_into().ok()?)),
                    ))
                }
                WIRE_I32 => {
                    let end = self.pos.checked_add(4)?;
                    let bytes = self.buf.get(self.pos..end)?;
                    self.pos = end;
                    Some((
                        field,
                        Field::I32(u32::from_le_bytes(bytes.try_into().ok()?)),
                    ))
                }
                _ => None, // groups are not part of the supported agent.v1 subset
            }
        }
    }
}

// ============================================================================
// Connect envelope framing
// ============================================================================

/// Connect end-of-stream flag (bit 1): the final frame carries JSON trailers.
const CONNECT_END_STREAM_FLAG: u8 = 0b0000_0010;
/// Connect compression flag (bit 0).
const CONNECT_COMPRESSED_FLAG: u8 = 0b0000_0001;
/// Upper bound on a single Connect frame's declared payload length. The length
/// prefix is server-controlled, so this caps how much we will buffer for one
/// frame; agent stream frames are small (per-delta), and 64 MiB is far above any
/// legitimate frame while still bounding memory against a hostile length prefix.
const MAX_CONNECT_FRAME_LEN: usize = 64 * 1024 * 1024;

/// Wrap a payload in a Connect envelope: `[flag][len: u32 BE][payload]`.
#[allow(clippy::cast_possible_truncation)] // request payloads are far below u32::MAX
fn encode_frame(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(flags);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// A fully-decoded Connect frame.
#[derive(Debug)]
struct ConnectFrame {
    end_stream: bool,
    compressed: bool,
    payload: Vec<u8>,
}

/// Incremental parser that reassembles complete Connect frames from arbitrarily
/// chunked byte input.
#[derive(Default)]
struct FrameBuffer {
    buf: Vec<u8>,
}

impl FrameBuffer {
    fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Pop the next complete frame if one is fully buffered.
    ///
    /// Returns `None` while the next frame is still incomplete, `Some(Ok(frame))`
    /// once a full frame is buffered, and `Some(Err(..))` if the frame's declared
    /// length exceeds [`MAX_CONNECT_FRAME_LEN`]. The length is attacker-influenced
    /// (a 4-byte prefix up to `u32::MAX`), so without the cap a single hostile or
    /// buggy prefix would make the buffer grow without bound waiting for bytes
    /// that never arrive — an out-of-memory vector. We can't resync past a frame
    /// whose length we don't trust, so an over-cap length is a fatal stream error.
    fn next_frame(&mut self) -> Option<Result<ConnectFrame>> {
        if self.buf.len() < 5 {
            return None;
        }
        let flags = self.buf[0];
        if flags & !(CONNECT_END_STREAM_FLAG | CONNECT_COMPRESSED_FLAG) != 0 {
            return Some(Err(connect::protocol("unsupported envelope flags")));
        }
        let len = u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if len > MAX_CONNECT_FRAME_LEN {
            return Some(Err(Error::api(format!(
                "Cursor stream frame length {len} exceeds the maximum of {MAX_CONNECT_FRAME_LEN} bytes"
            ))));
        }
        let total = 5usize.checked_add(len)?;
        if self.buf.len() < total {
            return None;
        }
        let payload = self.buf[5..total].to_vec();
        self.buf.drain(0..total);
        Some(Ok(ConnectFrame {
            end_stream: flags & CONNECT_END_STREAM_FLAG != 0,
            compressed: flags & CONNECT_COMPRESSED_FLAG != 0,
            payload,
        }))
    }
}

// ============================================================================
// Request encoding: pi Context -> AgentClientMessage bytes
// ============================================================================

// Field numbers (verified against agent.proto, package agent.v1):
//   AgentClientMessage.run_request              = 1
//   AgentRunRequest.action                      = 2
//   AgentRunRequest.model_details               = 3
//   AgentRunRequest.conversation_id             = 5
//   AgentRunRequest.custom_system_prompt        = 8
//   ConversationAction.user_message_action      = 1
//   UserMessageAction.user_message              = 1
//   UserMessage.text                            = 1
//   UserMessage.message_id                      = 2
//   ModelDetails.model_id                        = 1

fn request_field_len(len: usize) -> Result<usize> {
    let mut remaining = u64::try_from(len).map_err(|_| request_limit_error())?;
    let mut overhead = 2usize; // one-byte tag and at least one length byte
    while remaining >= 0x80 {
        remaining >>= 7;
        overhead += 1;
    }
    len.checked_add(overhead).ok_or_else(request_limit_error)
}

fn request_fields_len(lengths: &[usize]) -> Result<usize> {
    lengths.iter().try_fold(0usize, |total, len| {
        total
            .checked_add(request_field_len(*len)?)
            .ok_or_else(request_limit_error)
    })
}

/// Serialize a single-turn `AgentClientMessage { run_request: AgentRunRequest }`.
/// Compute the exact nested wire size first and write into one bounded buffer;
/// constructing every intermediate protobuf message duplicated the transcript
/// once for each wrapper before any admission check could run.
fn build_run_request(
    model_id: &str,
    system_prompt: Option<&str>,
    user_text: &str,
    conversation_id: &str,
    message_id: &str,
) -> Result<Vec<u8>> {
    let system_prompt = system_prompt.filter(|system| !system.is_empty());
    let user_message_len = request_fields_len(&[user_text.len(), message_id.len()])?;
    let user_action_len = request_field_len(user_message_len)?;
    let action_len = request_field_len(user_action_len)?;
    let model_len = request_field_len(model_id.len())?;
    let mut run_len = request_fields_len(&[action_len, model_len, conversation_id.len()])?;
    if let Some(system) = system_prompt {
        run_len = run_len
            .checked_add(request_field_len(system.len())?)
            .ok_or_else(request_limit_error)?;
    }
    let message_len = request_field_len(run_len)?;
    if message_len > MAX_REQUEST_BYTES || u32::try_from(message_len).is_err() {
        return Err(request_limit_error());
    }

    let mut message = Vec::new();
    message
        .try_reserve_exact(message_len)
        .map_err(|_| request_limit_error())?;
    pb::write_len_prefix(&mut message, 1, run_len);
    pb::write_len_prefix(&mut message, 2, action_len);
    pb::write_len_prefix(&mut message, 1, user_action_len);
    pb::write_len_prefix(&mut message, 1, user_message_len);
    pb::write_string(&mut message, 1, user_text);
    pb::write_string(&mut message, 2, message_id);
    pb::write_len_prefix(&mut message, 3, model_len);
    pb::write_string(&mut message, 1, model_id);
    pb::write_string(&mut message, 5, conversation_id);
    if let Some(system) = system_prompt {
        pb::write_string(&mut message, 8, system);
    }
    debug_assert_eq!(message.len(), message_len);
    Ok(message)
}

fn render_user_content(content: &UserContent) -> String {
    match content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(blocks) => {
            let mut out = String::new();
            for block in blocks {
                let line = match block {
                    ContentBlock::Text(text) => text.text.clone(),
                    ContentBlock::Media(media) => media.placeholder(),
                    _ => continue,
                };
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&line);
            }
            out
        }
    }
}

/// Build the effective `(custom_system_prompt, user_text)` pair for Cursor's
/// unary-request / streaming-response `AgentService/Run` endpoint, preserving
/// multi-turn conversation history, tool schemas, and `ToolResult` continuations.
fn build_cursor_turn_context(context: &Context<'_>) -> Result<(Option<String>, String)> {
    validate_request_context(context)?;
    let (last_user_idx, latest_user) =
        context
            .messages
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, msg)| match msg {
                Message::User(user) => Some((idx, render_user_content(&user.content))),
                Message::Custom(custom) if !custom.content.trim().is_empty() => {
                    Some((idx, custom.content.clone()))
                }
                _ => None,
            })
            .ok_or_else(|| Error::provider("cursor", "No user message to send to Cursor"))?;
    let has_trailing_tool_turns = context.messages[last_user_idx + 1..]
        .iter()
        .any(|msg| matches!(msg, Message::Assistant(_) | Message::ToolResult(_)));
    let history_end = if has_trailing_tool_turns {
        context.messages.len()
    } else {
        last_user_idx
    };

    let mut system_sections = Vec::new();
    if let Some(sys) = context.system_prompt.as_deref()
        && !sys.is_empty()
    {
        system_sections.push(sys.to_string());
    }
    if !context.tools.is_empty() {
        system_sections.push(crate::provider::format_prompt_tool_instructions(
            &context.tools,
        ));
    }
    // Cursor accepts one UserMessage per Run. Replay conversation data there:
    // tool output and earlier messages must never become custom_system_prompt.
    // Encode the transcript as JSON so content cannot introduce extra turns.
    let mut history = Vec::new();
    for message in &context.messages[..history_end] {
        let turn = match message {
            Message::User(user) => {
                serde_json::json!({"role": "user", "content": render_user_content(&user.content)})
            }
            Message::Assistant(assistant) => {
                let content: Vec<_> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => {
                            Some(serde_json::json!({"type": "text", "text": text.text}))
                        }
                        ContentBlock::ToolCall(call) => Some(serde_json::json!({
                            "type": "tool_call",
                            "id": call.id,
                            "name": call.name,
                            "arguments": call.arguments,
                        })),
                        _ => None,
                    })
                    .collect();
                if content.is_empty() {
                    continue;
                }
                serde_json::json!({"role": "assistant", "content": content})
            }
            Message::ToolResult(result) => {
                let text = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                serde_json::json!({
                    "role": "tool",
                    "id": result.tool_call_id,
                    "name": result.tool_name,
                    "is_error": result.is_error,
                    "content": text,
                })
            }
            Message::Custom(custom) if !custom.content.trim().is_empty() => {
                serde_json::json!({"role": "user", "content": custom.content})
            }
            Message::Custom(_) => continue,
        };
        history.push(turn);
    }

    let request = if has_trailing_tool_turns {
        "Continue the conversation using the latest assistant turn and tool results.".to_string()
    } else {
        latest_user
    };
    let user_text = if history.is_empty() {
        request
    } else {
        request_json(&serde_json::json!({"conversation_history": history, "request": request}))?
    };
    let effective_system = (!system_sections.is_empty()).then(|| system_sections.join("\n\n"));
    Ok((effective_system, user_text))
}

// ============================================================================
// Response decoding: AgentServerMessage bytes -> semantic events
// ============================================================================

// Field numbers (verified against agent.proto, package agent.v1):
//   AgentServerMessage.interaction_update             = 1
//   AgentServerMessage.conversation_checkpoint_update = 3 (ConversationStateStructure)
//   InteractionUpdate.text_delta                      = 1  (TextDeltaUpdate.text = 1)
//   InteractionUpdate.thinking_delta                  = 4  (ThinkingDeltaUpdate.text = 1)
//   InteractionUpdate.token_delta                     = 8  (TokenDeltaUpdate.tokens = 1)
//   InteractionUpdate.turn_ended                      = 14
//   ConversationStateStructure.token_details          = 5  (ConversationTokenDetails.used_tokens = 1)

/// A semantic event decoded from one `AgentServerMessage` frame.
#[derive(Debug, PartialEq, Eq)]
enum ServerEvent {
    TextDelta(String),
    ThinkingDelta(String),
    TokenDelta(i64),
    TurnEnded,
    UsedTokens(u64),
}

// Byte limits alone do not bound allocations from millions of tiny fields.
// These budgets cover the entire frame, including all recognized submessages.
const MAX_PROTOBUF_FIELDS: usize = 16_384;
const MAX_PROTOBUF_EVENTS: usize = 4_096;

fn invalid_protobuf() -> Error {
    connect::protocol("malformed Cursor protobuf")
}

fn next_proto_field<'a>(
    reader: &mut pb::Reader<'a>,
    remaining_fields: &mut usize,
) -> Result<Option<(u32, pb::Field<'a>)>> {
    if let Some(field) = reader.next_field() {
        *remaining_fields = remaining_fields
            .checked_sub(1)
            .ok_or_else(|| connect::protocol("Cursor protobuf field limit exceeded"))?;
        Ok(Some(field))
    } else {
        reader.finish()?;
        Ok(None)
    }
}

fn push_server_event(events: &mut Vec<ServerEvent>, event: ServerEvent) -> Result<()> {
    if events.len() >= MAX_PROTOBUF_EVENTS {
        return Err(connect::protocol("Cursor protobuf event limit exceeded"));
    }
    events.push(event);
    Ok(())
}

/// Decode and validate the complete frame before publishing any of its events.
/// Malformed trailing fields must not turn a valid prefix into a partial success.
fn decode_server_message(bytes: &[u8]) -> Result<Vec<ServerEvent>> {
    let mut remaining_fields = MAX_PROTOBUF_FIELDS;
    let mut events = Vec::new();
    let mut reader = pb::Reader::new(bytes);
    while let Some((field, value)) = next_proto_field(&mut reader, &mut remaining_fields)? {
        match (field, value) {
            (1, pb::Field::Len(inner)) => {
                decode_interaction_update(inner, &mut events, &mut remaining_fields)?;
            }
            (3, pb::Field::Len(inner)) => {
                if let Some(used) = decode_checkpoint_used_tokens(inner, &mut remaining_fields)? {
                    push_server_event(&mut events, ServerEvent::UsedTokens(used))?;
                }
            }
            (1 | 3, _) => return Err(invalid_protobuf()),
            _ => {}
        }
    }
    Ok(events)
}

fn decode_interaction_update(
    bytes: &[u8],
    events: &mut Vec<ServerEvent>,
    remaining_fields: &mut usize,
) -> Result<()> {
    let mut reader = pb::Reader::new(bytes);
    while let Some((field, value)) = next_proto_field(&mut reader, remaining_fields)? {
        match (field, value) {
            (1 | 4, pb::Field::Len(inner)) => {
                if let Some(text) = decode_delta_text(inner, remaining_fields)? {
                    let event = if field == 1 {
                        ServerEvent::TextDelta(text)
                    } else {
                        ServerEvent::ThinkingDelta(text)
                    };
                    push_server_event(events, event)?;
                }
            }
            (8, pb::Field::Len(inner)) => {
                if let Some(tokens) = decode_token_delta(inner, remaining_fields)? {
                    push_server_event(events, ServerEvent::TokenDelta(tokens))?;
                }
            }
            (14, pb::Field::Len(inner)) => {
                let mut terminal = pb::Reader::new(inner);
                while next_proto_field(&mut terminal, remaining_fields)?.is_some() {}
                push_server_event(events, ServerEvent::TurnEnded)?;
            }
            (1 | 4 | 8 | 14, _) => return Err(invalid_protobuf()),
            _ => {}
        }
    }
    Ok(())
}

/// Validate the whole delta, including fields after the text. Protobuf strings
/// require UTF-8; lossy replacement would silently change the model's answer.
fn decode_delta_text(bytes: &[u8], remaining_fields: &mut usize) -> Result<Option<String>> {
    let mut reader = pb::Reader::new(bytes);
    let mut text = None;
    while let Some((field, value)) = next_proto_field(&mut reader, remaining_fields)? {
        match (field, value) {
            (1, pb::Field::Len(raw)) => {
                text = Some(
                    std::str::from_utf8(raw)
                        .map_err(|_| invalid_protobuf())?
                        .to_string(),
                );
            }
            (1, _) => return Err(invalid_protobuf()),
            _ => {}
        }
    }
    Ok(text)
}

fn decode_varint_field_one(bytes: &[u8], remaining_fields: &mut usize) -> Result<Option<u64>> {
    let mut reader = pb::Reader::new(bytes);
    let mut result = None;
    while let Some((field, value)) = next_proto_field(&mut reader, remaining_fields)? {
        match (field, value) {
            (1, pb::Field::Varint(value)) => result = Some(value),
            (1, _) => return Err(invalid_protobuf()),
            _ => {}
        }
    }
    Ok(result)
}

/// Read `TokenDeltaUpdate.tokens` (field 1, int32 encoded as a varint).
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
fn decode_token_delta(bytes: &[u8], remaining_fields: &mut usize) -> Result<Option<i64>> {
    // proto3 int32 is sign-extended on the wire. Preserve negative deltas so
    // the usage accumulator can continue ignoring them instead of inflating it.
    Ok(decode_varint_field_one(bytes, remaining_fields)?.map(|raw| i64::from(raw as i32)))
}

/// Read `ConversationStateStructure.token_details.used_tokens` (5 -> 1).
fn decode_checkpoint_used_tokens(
    bytes: &[u8],
    remaining_fields: &mut usize,
) -> Result<Option<u64>> {
    let mut reader = pb::Reader::new(bytes);
    let mut used_tokens = None;
    while let Some((field, value)) = next_proto_field(&mut reader, remaining_fields)? {
        match (field, value) {
            (5, pb::Field::Len(token_details)) => {
                if let Some(used) = decode_varint_field_one(token_details, remaining_fields)? {
                    // Repeated singular message fields merge; an empty later
                    // token_details message must not erase an earlier value.
                    used_tokens = Some(used);
                }
            }
            (5, _) => return Err(invalid_protobuf()),
            _ => {}
        }
    }
    Ok(used_tokens)
}

// ============================================================================
// Streaming state machine: semantic events -> StreamEvent
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
}

/// Content decoded from a complete provider frame, held until its real block
/// count has been admitted. Tool envelopes can expand a single text delta into
/// many blocks; none of that frame's previews or usage may escape on refusal.
enum PreparedEvent {
    Provider(ServerEvent),
    ToolCall(crate::model::ToolCall),
}

/// Per-request streaming state: buffers Connect frames from the HTTP body and
/// turns decoded `AgentServerMessage`s into pi [`StreamEvent`]s.
struct StreamState {
    source: Pin<Box<dyn Stream<Item = std::io::Result<Vec<u8>>> + Send>>,
    frames: FrameBuffer,
    encoding: connect::Encoding,
    budget: stream_limits::Budget,
    partial: AssistantMessage,
    pending: VecDeque<StreamEvent>,
    /// The currently-open content block (index + kind), if any.
    open_block: Option<(usize, BlockKind)>,
    output_tokens: u64,
    used_tokens: Option<u64>,
    usage_observer: Option<crate::provider::UsageObserver>,
    /// Used only to redact this request's diagnostics; never serialized and
    /// released with the wire source at the terminal boundary.
    diagnostic_secrets: Vec<String>,
    error_message: Option<String>,
    allowed_tools: std::collections::HashSet<String>,
    tool_tag_parser: crate::provider::PromptToolCallParser,
    tool_call_count: usize,
    started: bool,
    finalized: bool,
    done: bool,
    transient_error_count: usize,
}

impl StreamState {
    fn new(
        source: Pin<Box<dyn Stream<Item = std::io::Result<Vec<u8>>> + Send>>,
        partial: AssistantMessage,
    ) -> Self {
        Self {
            source,
            frames: FrameBuffer::default(),
            encoding: connect::Encoding::default(),
            budget: stream_limits::Budget::default(),
            partial,
            pending: VecDeque::new(),
            open_block: None,
            output_tokens: 0,
            used_tokens: None,
            usage_observer: None,
            diagnostic_secrets: Vec::new(),
            error_message: None,
            allowed_tools: std::collections::HashSet::new(),
            tool_tag_parser: crate::provider::PromptToolCallParser::default(),
            tool_call_count: 0,
            started: false,
            finalized: false,
            done: false,
            transient_error_count: 0,
        }
    }

    fn with_allowed_tools(mut self, allowed_tools: std::collections::HashSet<String>) -> Self {
        self.allowed_tools = allowed_tools;
        self
    }

    fn with_usage_observer(mut self, observer: Option<crate::provider::UsageObserver>) -> Self {
        self.usage_observer = observer;
        self
    }

    #[cfg(test)]
    fn with_diagnostic_token(mut self, token: String) -> Self {
        self.diagnostic_secrets.push(token);
        self
    }

    fn with_diagnostic_secrets(mut self, secrets: Vec<String>) -> Self {
        self.diagnostic_secrets = secrets;
        self
    }

    /// A completed response remains exhausted when an SDK consumer polls it
    /// again. `unfold` itself must not be repolled after returning `None`.
    fn into_stream(self) -> Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>> {
        Box::pin(
            stream::unfold(self, |mut state| async move {
                state.next_event().await.map(|event| (event, state))
            })
            .fuse(),
        )
    }

    fn record_usage(&mut self, authoritative: bool) -> Result<()> {
        let output = self.output_tokens;
        let total = self.used_tokens.unwrap_or(output);
        // Token deltas accumulate output; checkpoints replace the aggregate.
        // The decoded protocol exposes no cache tiers or USD bill. Rebuild the
        // snapshot so a locally priced earlier value cannot become a wire bill.
        self.partial.usage = Usage {
            input: total.saturating_sub(output),
            output,
            cache_read: 0,
            cache_write: 0,
            total_tokens: total,
            ..Usage::default()
        };
        if let Some(observer) = &self.usage_observer {
            if authoritative {
                observer.observe_authoritative(&mut self.partial.usage)?;
            } else {
                observer.observe(&self.partial.usage)?;
            }
        }
        Ok(())
    }

    fn ensure_started(&mut self) {
        if !self.started {
            self.started = true;
            self.pending.push_back(StreamEvent::Start {
                partial: self.partial.clone(),
            });
        }
    }

    /// Release the response body and wire buffer immediately on termination,
    /// even if the consumer retains the stream after seeing its final event.
    /// Already accepted preview/terminal events remain available to drain.
    fn stop_reading(&mut self) {
        self.done = true;
        self.source = Box::pin(stream::empty());
        self.frames = FrameBuffer::default();
        self.tool_tag_parser = crate::provider::PromptToolCallParser::default();
        self.diagnostic_secrets.clear();
    }

    /// Close the currently-open content block, emitting its `*End` event.
    fn close_open_block(&mut self) {
        let Some((index, kind)) = self.open_block.take() else {
            return;
        };
        match kind {
            BlockKind::Text => {
                let content = match self.partial.content.get(index) {
                    Some(ContentBlock::Text(t)) => t.text.clone(),
                    _ => String::new(),
                };
                self.pending.push_back(StreamEvent::TextEnd {
                    content_index: index,
                    content,
                });
            }
            BlockKind::Thinking => {
                let content = match self.partial.content.get(index) {
                    Some(ContentBlock::Thinking(t)) => t.thinking.clone(),
                    _ => String::new(),
                };
                self.pending.push_back(StreamEvent::ThinkingEnd {
                    content_index: index,
                    content,
                });
            }
        }
    }

    /// Ensure a content block of `kind` is open, returning its index. Switching
    /// kinds closes the previous block first.
    fn ensure_block(&mut self, kind: BlockKind) -> usize {
        if let Some((index, open_kind)) = self.open_block {
            if open_kind == kind {
                return index;
            }
            self.close_open_block();
        }
        let index = self.partial.content.len();
        match kind {
            BlockKind::Text => {
                self.partial
                    .content
                    .push(ContentBlock::Text(TextContent::new("")));
                self.pending.push_back(StreamEvent::TextStart {
                    content_index: index,
                });
            }
            BlockKind::Thinking => {
                self.partial
                    .content
                    .push(ContentBlock::Thinking(ThinkingContent {
                        thinking: String::new(),
                        thinking_signature: None,
                    }));
                self.pending.push_back(StreamEvent::ThinkingStart {
                    content_index: index,
                });
            }
        }
        self.open_block = Some((index, kind));
        index
    }

    fn emit_raw_text_delta(&mut self, delta: String) {
        if delta.is_empty() {
            return;
        }
        self.ensure_started();
        let index = self.ensure_block(BlockKind::Text);
        if let Some(ContentBlock::Text(text)) = self.partial.content.get_mut(index) {
            text.text.push_str(&delta);
        }
        self.pending.push_back(StreamEvent::TextDelta {
            content_index: index,
            delta,
        });
    }

    fn emit_tool_call(&mut self, tool_call: crate::model::ToolCall) {
        self.ensure_started();
        self.close_open_block();
        let index = self.partial.content.len();
        let args_json =
            serde_json::to_string(&tool_call.arguments).unwrap_or_else(|_| "{}".to_string());
        let id = tool_call.id.clone();
        let name = tool_call.name.clone();
        self.partial
            .content
            .push(ContentBlock::ToolCall(tool_call.clone()));
        self.pending.push_back(StreamEvent::ToolCallStart {
            content_index: index,
            id,
            name,
        });
        self.pending.push_back(StreamEvent::ToolCallDelta {
            content_index: index,
            delta: args_json,
        });
        self.pending.push_back(StreamEvent::ToolCallEnd {
            content_index: index,
            tool_call,
        });
        self.tool_call_count = self.tool_call_count.saturating_add(1);
    }

    fn stage_event(
        event: PreparedEvent,
        budget: &mut stream_limits::Budget,
        open_kind: &mut Option<BlockKind>,
        prepared: &mut Vec<PreparedEvent>,
    ) -> Result<()> {
        let next_kind = match &event {
            PreparedEvent::Provider(ServerEvent::TextDelta(text)) if !text.is_empty() => {
                Some(BlockKind::Text)
            }
            PreparedEvent::Provider(ServerEvent::ThinkingDelta(text)) if !text.is_empty() => {
                Some(BlockKind::Thinking)
            }
            PreparedEvent::ToolCall(_) => {
                budget.admit_blocks(1)?;
                *open_kind = None;
                prepared.push(event);
                return Ok(());
            }
            _ => None,
        };
        if let Some(kind) = next_kind {
            if *open_kind != Some(kind) {
                budget.admit_blocks(1)?;
            }
            *open_kind = Some(kind);
        }
        prepared.push(event);
        Ok(())
    }

    fn stage_prompt_parts(
        &mut self,
        flush_incomplete: bool,
        budget: &mut stream_limits::Budget,
        open_kind: &mut Option<BlockKind>,
        prepared: &mut Vec<PreparedEvent>,
    ) -> Result<()> {
        while let Some(part) = self
            .tool_tag_parser
            .next(&self.allowed_tools, flush_incomplete)
        {
            let event = match part {
                crate::provider::PromptToolCallPart::Text(text) => {
                    PreparedEvent::Provider(ServerEvent::TextDelta(text))
                }
                crate::provider::PromptToolCallPart::ToolCall(call) => {
                    PreparedEvent::ToolCall(call)
                }
            };
            Self::stage_event(event, budget, open_kind, prepared)?;
        }
        Ok(())
    }

    fn prepare_events(&mut self, events: Vec<ServerEvent>) -> Result<Vec<PreparedEvent>> {
        let mut budget = self.budget.clone();
        // Refuse raw bytes/events before allocating parsed tool calls. The
        // lightweight budget is speculative; the large parser buffer is not
        // cloned. Any later failure permanently terminates this stream.
        budget.admit_with_blocks(&events, 0)?;
        let mut open_kind = self.open_block.map(|(_, kind)| kind);
        let mut prepared = Vec::new();
        for event in events {
            match event {
                ServerEvent::TextDelta(delta) if !self.allowed_tools.is_empty() => {
                    self.tool_tag_parser.push(&delta);
                    self.stage_prompt_parts(false, &mut budget, &mut open_kind, &mut prepared)?;
                }
                event => Self::stage_event(
                    PreparedEvent::Provider(event),
                    &mut budget,
                    &mut open_kind,
                    &mut prepared,
                )?,
            }
        }
        self.budget = budget;
        Ok(prepared)
    }

    fn apply_prepared(&mut self, event: PreparedEvent) {
        match event {
            PreparedEvent::Provider(event) => self.apply(event),
            PreparedEvent::ToolCall(call) => self.emit_tool_call(call),
        }
    }

    fn apply(&mut self, event: ServerEvent) {
        match event {
            ServerEvent::TextDelta(delta) => {
                self.emit_raw_text_delta(delta);
            }
            ServerEvent::ThinkingDelta(delta) => {
                if delta.is_empty() {
                    return;
                }
                self.ensure_started();
                let index = self.ensure_block(BlockKind::Thinking);
                if let Some(ContentBlock::Thinking(thinking)) = self.partial.content.get_mut(index)
                {
                    thinking.thinking.push_str(&delta);
                }
                self.pending.push_back(StreamEvent::ThinkingDelta {
                    content_index: index,
                    delta,
                });
            }
            ServerEvent::TokenDelta(tokens) => {
                if tokens > 0 {
                    self.output_tokens = self
                        .output_tokens
                        .saturating_add(u64::try_from(tokens).unwrap_or(0));
                }
            }
            ServerEvent::UsedTokens(used) => {
                self.used_tokens = Some(used);
            }
            ServerEvent::TurnEnded => {
                // An application-level turn marker cannot stand in for the
                // Connect terminal frame, which may still carry a failure.
            }
        }
    }

    /// Process one Connect frame, buffering the resulting pi events.
    fn process_frame(&mut self, frame: &ConnectFrame) -> Result<()> {
        if self.done {
            return Err(connect::protocol("frame received after stream termination"));
        }
        let result = self.process_frame_inner(frame);
        if result.is_err() {
            // A direct decoder caller must not be able to recover from a
            // rejected frame by appending a successful terminal afterward.
            self.stop_reading();
        }
        result
    }

    fn process_frame_inner(&mut self, frame: &ConnectFrame) -> Result<()> {
        self.budget.frame()?;
        let payload = self.encoding.decode(&frame.payload, frame.compressed)?;
        self.budget.decoded(payload.len())?;
        if frame.end_stream {
            // Invalid or absent terminal metadata must never promote partial
            // output to a successful assistant message.
            self.error_message = connect::terminal_error(
                &payload,
                self.diagnostic_secrets.iter().map(String::as_str),
            )?;
            self.finalize()?;
            // The end-of-stream frame is the protocol terminator: stop reading so
            // we neither process data frames that arrive after `Done` nor block on
            // `source.next()` if the server holds the HTTP body open. `finalize`
            // has already enqueued the terminal `Done`/`Error` into `pending`,
            // which `next_event` drains before it observes `done`.
            self.stop_reading();
            return Ok(());
        }
        let events = decode_server_message(&payload)?;
        let has_usage = events.iter().any(|event| {
            matches!(
                event,
                ServerEvent::TokenDelta(_) | ServerEvent::UsedTokens(_)
            )
        });
        let prepared = self.prepare_events(events)?;
        for event in prepared {
            self.apply_prepared(event);
        }
        if has_usage {
            // An accepted frame can report usage without producing a public
            // event. Retain it before pending reads, cancellation or a later
            // malformed frame can drop this request's private counters.
            self.record_usage(false)?;
        }
        Ok(())
    }

    /// Emit the closing events (open-block `*End`, then `Done`/`Error`).
    fn finalize(&mut self) -> Result<()> {
        if self.finalized {
            return Ok(());
        }
        let mut budget = self.budget.clone();
        let mut open_kind = self.open_block.map(|(_, kind)| kind);
        let mut prepared = Vec::new();
        self.stage_prompt_parts(true, &mut budget, &mut open_kind, &mut prepared)?;
        self.budget = budget;
        // The validated Connect terminator makes the latest counters final.
        // Publish that correction before buffered Start/*End events permit
        // the caller to drop the stream without consuming Done or Error.
        self.record_usage(true)?;
        self.finalized = true;
        for event in prepared {
            self.apply_prepared(event);
        }
        self.ensure_started();
        self.close_open_block();

        if let Some(message) = self.error_message.take() {
            self.partial.stop_reason = StopReason::Error;
            self.partial.error_message = Some(message);
            self.pending.push_back(StreamEvent::Error {
                reason: StopReason::Error,
                error: self.partial.clone(),
            });
        } else {
            let reason = if self.tool_call_count > 0 {
                StopReason::ToolUse
            } else {
                StopReason::Stop
            };
            self.partial.stop_reason = reason;
            self.pending.push_back(StreamEvent::Done {
                reason,
                message: self.partial.clone(),
            });
        }
        Ok(())
    }

    /// Produce the next [`StreamEvent`], reading and framing more of the HTTP
    /// body as needed. Returns `None` once the stream is fully drained.
    async fn next_event(&mut self) -> Option<Result<StreamEvent>> {
        loop {
            if self.done && self.pending.is_empty() {
                return None;
            }
            self.budget.cooperate().await;
            if let Some(event) = self.pending.pop_front() {
                return Some(Ok(event));
            }
            if self.done {
                return None;
            }

            match self.frames.next_frame() {
                Some(Ok(frame)) => {
                    if let Err(err) = self.process_frame(&frame) {
                        return Some(Err(err));
                    }
                    continue;
                }
                Some(Err(err)) => {
                    // Malformed framing (e.g. an over-cap length prefix): the
                    // stream can't be resynced, so surface it and stop reading.
                    self.stop_reading();
                    return Some(Err(err));
                }
                None => {}
            }

            match self.source.next().await {
                Some(Ok(chunk)) => {
                    if let Err(err) = self.budget.receive(chunk.len()) {
                        self.stop_reading();
                        return Some(Err(err));
                    }
                    self.transient_error_count = 0;
                    self.frames.push(&chunk);
                }
                Some(Err(err)) => {
                    // Treat the same transient I/O kinds as the SSE providers do.
                    const MAX_CONSECUTIVE_TRANSIENT_ERRORS: usize = 5;
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WriteZero
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) {
                        self.transient_error_count += 1;
                        if self.transient_error_count <= MAX_CONSECUTIVE_TRANSIENT_ERRORS {
                            continue;
                        }
                    }
                    self.stop_reading();
                    return Some(Err(Error::sse(&err)));
                }
                None => {
                    let message = if self.frames.buf.is_empty() {
                        "PI_CURSOR_STREAM_INCOMPLETE: response ended without a Connect terminal frame"
                    } else {
                        "PI_CURSOR_STREAM_INCOMPLETE: response ended inside a Connect frame"
                    };
                    self.stop_reading();
                    // Actual EOF is a transport interruption. Preserve the
                    // existing incomplete-stream marker while using the same
                    // source-classified recovery path as other providers.
                    return Some(Err(Error::sse(&std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        message,
                    ))));
                }
            }
        }
    }
}

// ============================================================================
// Provider
// ============================================================================

/// Native Cursor CLI provider.
pub struct CursorProvider {
    client: Client,
    model: String,
    base_url: String,
    provider: String,
    compat: Option<crate::models::CompatConfig>,
}

impl CursorProvider {
    /// Create a new Cursor provider for `model`.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            client: Client::new(),
            model: model.into(),
            base_url: CURSOR_API_URL.to_string(),
            provider: "cursor".to_string(),
            compat: None,
        }
    }

    /// Override the provider name reported in streamed events.
    #[must_use]
    pub fn with_provider_name(mut self, provider: impl Into<String>) -> Self {
        self.provider = provider.into();
        self
    }

    /// Override the Connect endpoint URL.
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Apply catalog request headers. JSON request-field overrides do not
    /// apply to Cursor's protobuf transport.
    #[must_use]
    pub fn with_compat(mut self, compat: Option<crate::models::CompatConfig>) -> Self {
        self.compat = compat;
        self
    }

    /// Use a custom HTTP client (VCR / test harness).
    #[must_use]
    pub fn with_client(mut self, client: Client) -> Self {
        self.client = client;
        self
    }

    fn request_headers(
        &self,
        options: &StreamOptions,
    ) -> Result<std::collections::HashMap<String, String>> {
        let compatibility = self
            .compat
            .as_ref()
            .and_then(|compat| compat.custom_headers.as_ref());
        let mut bytes = 0usize;
        for layer in compatibility
            .into_iter()
            .chain(std::iter::once(&options.headers))
        {
            if layer.len() > 100 {
                return Err(Error::config(
                    "Cursor custom headers exceed the header count limit",
                ));
            }
            for (name, value) in layer {
                bytes = bytes.saturating_add(name.len()).saturating_add(value.len());
                if bytes > 64 * 1024 {
                    return Err(Error::config(
                        "Cursor custom headers exceed the 64 KiB byte limit",
                    ));
                }
            }
        }
        let headers =
            super::resolve_request_headers(compatibility, &options.headers, &["authorization"])?;
        // These fields describe bytes the adapter owns. Letting a custom
        // header claim another encoding/length corrupts an otherwise valid
        // request; Host changes also separate credential authority from the
        // configured endpoint. Matching declarations remain harmless.
        for (name, value) in &headers {
            let valid = match name.as_str() {
                "content-type" => value.eq_ignore_ascii_case("application/connect+proto"),
                "connect-protocol-version" => value == "1",
                "connect-accept-encoding" => value.eq_ignore_ascii_case(connect::ACCEPT_ENCODING),
                "content-length" | "transfer-encoding" | "host" | "connect-content-encoding" => false,
                _ => true,
            };
            if !valid {
                return Err(Error::config(format!(
                    "Cursor request header {name:?} conflicts with the configured endpoint or Connect framing"
                )));
            }
        }
        Ok(headers)
    }
}

fn request_diagnostic_secrets(
    token: Option<&str>,
    headers: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    let mut secrets = token.into_iter().map(ToString::to_string).collect::<Vec<_>>();
    for (name, value) in headers {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        secrets.push(value.to_string());
        if matches!(name.as_str(), "authorization" | "proxy-authorization")
            && let Some(separator) = value.find(char::is_whitespace)
        {
            let credential = value[separator..].trim();
            if !credential.is_empty() {
                secrets.push(credential.to_string());
            }
        }
    }
    secrets
}

/// Resolve the Cursor access token from the request options / environment.
///
/// Cursor's own CLI keeps a browser-issued JWT; pi feeds provider credentials
/// through `StreamOptions::api_key` (populated by `/login` or the auth store),
/// falling back to the `CURSOR_API_KEY` / `CURSOR_ACCESS_TOKEN` env vars.
fn pick_token(inline: Option<&str>, env_token: Option<&str>) -> Option<String> {
    inline
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            env_token
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
        })
}

#[async_trait]
impl Provider for CursorProvider {
    fn name(&self) -> &str {
        &self.provider
    }

    fn api(&self) -> &str {
        CURSOR_API_NAME
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn capabilities(&self) -> crate::provider::ProviderCapabilities {
        crate::provider::ProviderCapabilities {
            multi_turn: true,
            tool_use: true,
            native_tool_wire: false,
            streaming: true,
            vision: false,
            authoritative_usage: true,
        }
    }

    async fn stream(
        &self,
        context: &Context<'_>,
        options: &StreamOptions,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>> {
        // Native agent sessions have already projected unsupported images to
        // text. Direct callers must not send a question stripped of its image.
        let latest_user = context.messages.iter().rev().find_map(|msg| match msg {
            Message::User(user) => Some(&user.content),
            _ => None,
        });
        if let Some(UserContent::Blocks(blocks)) = latest_user
            && blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::Image(_)))
        {
            return Err(Error::provider(
                &self.provider,
                "Cursor does not support image input in the latest user message",
            ));
        }

        let mut headers = self.request_headers(options)?;
        let token = if headers.contains_key("authorization") {
            None
        } else {
            let env_token = std::env::var("CURSOR_API_KEY")
                .ok()
                .filter(|token| !token.trim().is_empty())
                .or_else(|| std::env::var("CURSOR_ACCESS_TOKEN").ok());
            pick_token(options.api_key.as_deref(), env_token.as_deref())
        };
        if token.as_ref().is_some_and(|value| value.len() > 64 * 1024) {
            return Err(Error::config(
                "Cursor credential exceeds the header byte limit",
            ));
        }
        let authorization = headers
            .get("authorization")
            .cloned()
            .or_else(|| token.as_ref().map(|token| format!("Bearer {token}")))
            .ok_or_else(|| {
                Error::provider(
                    &self.provider,
                    "Missing Cursor credentials. Run /login cursor or set CURSOR_API_KEY.",
                )
            })?;
        headers.insert("authorization".to_string(), authorization);
        let diagnostic_secrets = request_diagnostic_secrets(token.as_deref(), &headers);

        let (effective_system, user_text) = build_cursor_turn_context(context)?;
        let conversation_id = Uuid::new_v4().to_string();
        let message_id = Uuid::new_v4().to_string();
        let request_id = Uuid::new_v4().to_string();

        // `before_provider_request` (bd-dzddo) is deliberately not wired
        // here: the wire format is Connect+protobuf framing, not JSON, so the
        // hook's JSON-payload rewrite contract cannot apply.
        let request_body = build_run_request(
            &self.model,
            effective_system.as_deref(),
            &user_text,
            &conversation_id,
            &message_id,
        )?;
        let framed = encode_frame(0, &request_body);

        let mut request = self
            .client
            .post(&self.base_url)
            .header("content-type", "application/connect+proto")
            .header("connect-protocol-version", "1")
            .header("connect-accept-encoding", connect::ACCEPT_ENCODING)
            .header("x-ghost-mode", "true")
            .header("x-cursor-client-type", "cli")
            .header("x-cursor-client-version", CURSOR_CLIENT_VERSION)
            .header("x-request-id", request_id)
            .body(framed);
        for (name, value) in &headers {
            request = request.try_header(name, value)?;
        }

        let response = Box::pin(request.send()).await?;
        let status = response.status();
        if !(200..300).contains(&status) {
            let body = match response.text_limited(MAX_ERROR_BODY_BYTES).await {
                Ok(body) => {
                    connect::diagnostic_detail(&body, diagnostic_secrets.iter().map(String::as_str))
                }
                Err(_) => format!(
                    "response body could not be read within the {MAX_ERROR_BODY_BYTES}-byte diagnostic limit"
                ),
            };
            return Err(Error::provider(
                &self.provider,
                format!("Cursor API error (HTTP {status}): {body}"),
            ));
        }
        let encoding = connect::Encoding::from_headers(response.headers())?;

        let partial = AssistantMessage {
            api: CURSOR_API_NAME.to_string(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            timestamp: Utc::now().timestamp_millis(),
            stop_details: None,
            ..AssistantMessage::default()
        };

        let allowed_tools: std::collections::HashSet<String> =
            context.tools.iter().map(|t| t.name.clone()).collect();
        let mut state = StreamState::new(response.bytes_stream(), partial)
            .with_allowed_tools(allowed_tools)
            .with_usage_observer(options.usage_observer.clone())
            .with_diagnostic_secrets(diagnostic_secrets);
        state.encoding = encoding;
        Ok(state.into_stream())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── protobuf codec ──────────────────────────────────────────────────

    #[test]
    fn varint_round_trip() {
        for value in [
            0u64,
            1,
            127,
            128,
            300,
            16_384,
            u64::from(u32::MAX),
            u64::MAX,
        ] {
            let mut buf = Vec::new();
            pb::write_varint(&mut buf, value);
            let mut reader = pb::Reader::new(&buf);
            // A bare varint is not a tagged field, so read it via a synthetic tag.
            let mut tagged = Vec::new();
            pb::write_varint(&mut tagged, 1u64 << 3); // field 1, varint
            tagged.extend_from_slice(&buf);
            let mut r2 = pb::Reader::new(&tagged);
            match r2.next_field() {
                Some((1, pb::Field::Varint(got))) => assert_eq!(got, value),
                other => panic!("expected varint {value}, got {:?}", other.map(|(f, _)| f)),
            }
            let _ = reader.next_field();
        }
    }

    #[test]
    fn reader_skips_unknown_fields() {
        // Encode field 2 (string) then field 1 (string); reader should surface both.
        let mut buf = Vec::new();
        pb::write_string(&mut buf, 2, "second");
        pb::write_string(&mut buf, 1, "first");
        let mut reader = pb::Reader::new(&buf);
        let mut seen = Vec::new();
        while let Some((field, value)) = reader.next_field() {
            if let pb::Field::Len(raw) = value {
                seen.push((field, String::from_utf8_lossy(raw).into_owned()));
            }
        }
        assert_eq!(
            seen,
            vec![(2, "second".to_string()), (1, "first".to_string())]
        );
    }

    // ── Connect framing ─────────────────────────────────────────────────

    #[test]
    fn frame_encode_then_parse_across_chunks() {
        let mut a = encode_frame(0, b"hello");
        let b = encode_frame(CONNECT_END_STREAM_FLAG, b"{}");
        a.extend_from_slice(&b);

        let mut fb = FrameBuffer::default();
        // Feed one byte at a time to exercise reassembly.
        let mut frames = Vec::new();
        for byte in &a {
            fb.push(&[*byte]);
            while let Some(frame) = fb.next_frame() {
                frames.push(frame.expect("valid frame"));
            }
        }
        assert_eq!(frames.len(), 2);
        assert!(!frames[0].end_stream);
        assert_eq!(frames[0].payload, b"hello");
        assert!(frames[1].end_stream);
        assert_eq!(frames[1].payload, b"{}");
    }

    #[test]
    fn frame_length_prefix_is_big_endian() {
        let frame = encode_frame(0, &[0xAB, 0xCD]);
        assert_eq!(&frame[0..5], &[0x00, 0x00, 0x00, 0x00, 0x02]);
    }

    #[test]
    fn frame_over_max_length_is_error_not_unbounded_buffering() {
        // A hostile/buggy length prefix declaring more than MAX_CONNECT_FRAME_LEN
        // must be reported as an error rather than making FrameBuffer grow without
        // bound waiting for bytes that will never arrive.
        let mut header = vec![0u8]; // flags
        let over = u32::try_from(MAX_CONNECT_FRAME_LEN).expect("cap fits in u32") + 1;
        header.extend_from_slice(&over.to_be_bytes());
        let mut fb = FrameBuffer::default();
        fb.push(&header);
        match fb.next_frame() {
            Some(Err(_)) => {}
            other => panic!("expected Some(Err(..)) for over-cap frame length, got {other:?}"),
        }
    }

    #[test]
    fn frame_at_max_length_boundary_is_accepted() {
        // A length exactly at the cap is allowed (only strictly-greater is rejected).
        let payload = vec![0x7u8; 3];
        let mut fb = FrameBuffer::default();
        fb.push(&encode_frame(0, &payload));
        let frame = fb
            .next_frame()
            .expect("frame buffered")
            .expect("within cap");
        assert_eq!(frame.payload, payload);
    }

    // ── request encoding ────────────────────────────────────────────────

    /// Walk into a nested length-delimited field by number.
    fn descend(bytes: &[u8], field: u32) -> Option<&[u8]> {
        let mut reader = pb::Reader::new(bytes);
        while let Some((f, value)) = reader.next_field() {
            if f == field {
                if let pb::Field::Len(inner) = value {
                    return Some(inner);
                }
            }
        }
        None
    }

    fn read_string(bytes: &[u8], field: u32) -> Option<String> {
        let mut reader = pb::Reader::new(bytes);
        while let Some((f, value)) = reader.next_field() {
            if f == field {
                if let pb::Field::Len(raw) = value {
                    return Some(String::from_utf8_lossy(raw).into_owned());
                }
            }
        }
        None
    }

    #[test]
    fn build_run_request_round_trips_all_fields() {
        let bytes = build_run_request(
            "claude-4.5-sonnet",
            Some("You are Pi."),
            "hello cursor",
            "conv-123",
            "msg-456",
        )
        .expect("bounded request");
        // AgentClientMessage.run_request (1) -> AgentRunRequest
        let run_request = descend(&bytes, 1).expect("run_request");
        // model_details (3) -> model_id (1)
        let model_details = descend(run_request, 3).expect("model_details");
        assert_eq!(
            read_string(model_details, 1).as_deref(),
            Some("claude-4.5-sonnet")
        );
        // conversation_id (5) + custom_system_prompt (8)
        assert_eq!(read_string(run_request, 5).as_deref(), Some("conv-123"));
        assert_eq!(read_string(run_request, 8).as_deref(), Some("You are Pi."));
        // action (2) -> user_message_action (1) -> user_message (1) -> text (1)
        let action = descend(run_request, 2).expect("action");
        let uma = descend(action, 1).expect("user_message_action");
        let user_message = descend(uma, 1).expect("user_message");
        assert_eq!(
            read_string(user_message, 1).as_deref(),
            Some("hello cursor")
        );
        assert_eq!(read_string(user_message, 2).as_deref(), Some("msg-456"));
    }

    #[test]
    fn build_run_request_omits_empty_system_prompt() {
        let bytes = build_run_request("m", Some(""), "hi", "c", "msg").unwrap();
        let run_request = descend(&bytes, 1).expect("run_request");
        assert!(read_string(run_request, 8).is_none());
        let bytes_none = build_run_request("m", None, "hi", "c", "msg").unwrap();
        let rr = descend(&bytes_none, 1).expect("run_request");
        assert!(read_string(rr, 8).is_none());
    }

    #[test]
    fn multi_turn_history_stays_in_user_message_without_a_system_prompt() {
        use crate::model::{AssistantMessage, UserMessage};
        use std::sync::Arc;
        let messages = vec![
            Message::User(UserMessage {
                content: UserContent::Text("first".into()),
                timestamp: 0,
            }),
            Message::Assistant(Arc::new(AssistantMessage::default())),
            Message::User(UserMessage {
                content: UserContent::Text("second".into()),
                timestamp: 0,
            }),
        ];
        let ctx = Context::owned(None, messages, Vec::new());
        let (system, user) = build_cursor_turn_context(&ctx).expect("user turn");
        assert!(system.is_none());
        let payload: serde_json::Value = serde_json::from_str(&user).expect("conversation JSON");
        assert_eq!(payload["request"], "second");
        assert_eq!(
            payload["conversation_history"],
            serde_json::json!([{"role": "user", "content": "first"}])
        );
    }

    #[test]
    fn custom_inputs_reach_the_cursor_user_message_and_keep_their_order() {
        use crate::model::{CustomMessage, UserMessage};

        let custom = |content: &str| {
            Message::Custom(CustomMessage {
                content: content.into(),
                custom_type: "extension-event".into(),
                display: false,
                details: Some(serde_json::json!({"private": "host-only"})),
                timestamp: 0,
            })
        };
        let ctx = Context::owned(None, vec![custom("extension prompt")], Vec::new());
        let (system, user) = build_cursor_turn_context(&ctx).expect("custom-only turn");
        assert!(system.is_none());
        assert_eq!(user, "extension prompt");

        let messages = vec![
            custom("earlier extension input"),
            Message::User(UserMessage {
                content: UserContent::Text("original task".into()),
                timestamp: 0,
            }),
            custom("correct the interrupted draft"),
        ];
        let ctx = Context::owned(Some("system".into()), messages, Vec::new());
        let (system, user) = build_cursor_turn_context(&ctx).expect("retry turn");
        let bytes = build_run_request("model", system.as_deref(), &user, "c", "m").unwrap();
        let run = descend(&bytes, 1).unwrap();
        assert_eq!(read_string(run, 8).as_deref(), Some("system"));
        let action = descend(run, 2).unwrap();
        let user_action = descend(action, 1).unwrap();
        let message = descend(user_action, 1).unwrap();
        let text = read_string(message, 1).unwrap();
        let payload: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "conversation_history": [
                    {"role": "user", "content": "earlier extension input"},
                    {"role": "user", "content": "original task"}
                ],
                "request": "correct the interrupted draft"
            }),
        );
    }

    #[test]
    fn single_turn_preserves_plain_user_text() {
        use crate::model::UserMessage;
        let messages = vec![Message::User(UserMessage {
            content: UserContent::Blocks(vec![
                ContentBlock::Text(TextContent::new("line one")),
                ContentBlock::Text(TextContent::new("line two")),
            ]),
            timestamp: 0,
        })];
        let ctx = Context::owned(None, messages, Vec::new());
        let (system, user) = build_cursor_turn_context(&ctx).expect("user turn");
        assert!(system.is_none());
        assert_eq!(user, "line one\nline two");
    }

    // ── response decoding ───────────────────────────────────────────────

    /// Build an `InteractionUpdate` frame with a single `*DeltaUpdate` child.
    fn interaction_update(field: u32, text: &str) -> Vec<u8> {
        let mut delta = Vec::new();
        pb::write_string(&mut delta, 1, text); // TextDeltaUpdate.text = 1
        let mut update = Vec::new();
        pb::write_len_delim(&mut update, field, &delta);
        let mut server = Vec::new();
        pb::write_len_delim(&mut server, 1, &update); // interaction_update = 1
        server
    }

    fn token_delta_message(tokens: u64) -> Vec<u8> {
        let mut td = Vec::new();
        pb::write_varint(&mut td, 1u64 << 3); // TokenDeltaUpdate.tokens = 1, varint
        pb::write_varint(&mut td, tokens);
        let mut update = Vec::new();
        pb::write_len_delim(&mut update, 8, &td); // token_delta = 8
        let mut server = Vec::new();
        pb::write_len_delim(&mut server, 1, &update);
        server
    }

    fn checkpoint_message(used: u64) -> Vec<u8> {
        let mut details = Vec::new();
        pb::write_varint(&mut details, 1u64 << 3); // used_tokens = 1
        pb::write_varint(&mut details, used);
        let mut state = Vec::new();
        pb::write_len_delim(&mut state, 5, &details); // token_details = 5
        let mut server = Vec::new();
        pb::write_len_delim(&mut server, 3, &state); // conversation_checkpoint_update = 3
        server
    }

    #[test]
    fn decode_text_and_thinking_deltas() {
        assert_eq!(
            decode_server_message(&interaction_update(1, "hi")).unwrap(),
            vec![ServerEvent::TextDelta("hi".into())]
        );
        assert_eq!(
            decode_server_message(&interaction_update(4, "pondering")).unwrap(),
            vec![ServerEvent::ThinkingDelta("pondering".into())]
        );
    }

    #[test]
    fn decode_token_and_checkpoint() {
        assert_eq!(
            decode_server_message(&token_delta_message(7)).unwrap(),
            vec![ServerEvent::TokenDelta(7)]
        );
        assert_eq!(
            decode_server_message(&checkpoint_message(1234)).unwrap(),
            vec![ServerEvent::UsedTokens(1234)]
        );
    }

    // ── streaming state machine ─────────────────────────────────────────

    /// Drive `StreamState` synchronously over a set of Connect data frames plus
    /// a terminal end-stream frame, collecting the emitted pi events.
    fn drive(frames: &[Vec<u8>], end_stream_json: &[u8]) -> Vec<StreamEvent> {
        let empty: Pin<Box<dyn Stream<Item = std::io::Result<Vec<u8>>> + Send>> =
            Box::pin(stream::empty());
        let mut state = StreamState::new(empty, AssistantMessage::default());
        for frame in frames {
            state
                .process_frame(&ConnectFrame {
                    end_stream: false,
                    compressed: false,
                    payload: frame.clone(),
                })
                .expect("data frame");
        }
        state
            .process_frame(&ConnectFrame {
                end_stream: true,
                compressed: false,
                payload: end_stream_json.to_vec(),
            })
            .expect("end frame");
        state.pending.drain(..).collect()
    }

    #[test]
    fn stream_state_emits_ordered_text_events() {
        let events = drive(
            &[
                interaction_update(1, "Hello"),
                interaction_update(1, ", world"),
                token_delta_message(5),
                checkpoint_message(42),
            ],
            b"{}",
        );

        let mut it = events.iter();
        assert!(matches!(it.next(), Some(StreamEvent::Start { .. })));
        assert!(matches!(
            it.next(),
            Some(StreamEvent::TextStart { content_index: 0 })
        ));
        assert!(matches!(
            it.next(),
            Some(StreamEvent::TextDelta { delta, .. }) if delta == "Hello"
        ));
        assert!(matches!(
            it.next(),
            Some(StreamEvent::TextDelta { delta, .. }) if delta == ", world"
        ));
        assert!(matches!(
            it.next(),
            Some(StreamEvent::TextEnd { content, .. }) if content == "Hello, world"
        ));
        match it.next() {
            Some(StreamEvent::Done { reason, message }) => {
                assert_eq!(*reason, StopReason::Stop);
                assert_eq!(message.usage.output, 5);
                assert_eq!(message.usage.total_tokens, 42);
                assert_eq!(message.usage.input, 37);
                assert_eq!(message.usage.cache_read, 0);
            }
            other => panic!("expected Done, got {other:?}"),
        }
        assert!(it.next().is_none());
    }

    #[test]
    fn stream_state_switches_thinking_to_text_block() {
        let events = drive(
            &[
                interaction_update(4, "let me think"),
                interaction_update(1, "answer"),
            ],
            b"{}",
        );
        // Start, ThinkingStart(0), ThinkingDelta, ThinkingEnd(0),
        // TextStart(1), TextDelta, TextEnd(1), Done
        assert!(matches!(events[0], StreamEvent::Start { .. }));
        assert!(matches!(
            events[1],
            StreamEvent::ThinkingStart { content_index: 0 }
        ));
        assert!(matches!(events[2], StreamEvent::ThinkingDelta { .. }));
        assert!(matches!(
            events[3],
            StreamEvent::ThinkingEnd {
                content_index: 0,
                ..
            }
        ));
        assert!(matches!(
            events[4],
            StreamEvent::TextStart { content_index: 1 }
        ));
        assert!(matches!(events[5], StreamEvent::TextDelta { .. }));
        assert!(matches!(
            events[6],
            StreamEvent::TextEnd {
                content_index: 1,
                ..
            }
        ));
        assert!(matches!(events[7], StreamEvent::Done { .. }));
    }

    #[test]
    fn stream_state_surfaces_end_stream_error() {
        let events = drive(
            &[interaction_update(1, "partial")],
            br#"{"error":{"code":"unknown","message":"boom"}}"#,
        );
        match events.last() {
            Some(StreamEvent::Error { reason, error }) => {
                assert_eq!(*reason, StopReason::Error);
                assert_eq!(
                    error.error_message.as_deref(),
                    Some("PI_CONNECT_ERROR[unknown]: boom")
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    // ── token resolution ────────────────────────────────────────────────

    #[test]
    fn pick_token_precedence() {
        assert_eq!(
            pick_token(Some("inline"), Some("env")).as_deref(),
            Some("inline")
        );
        assert_eq!(pick_token(Some("  "), Some("env")).as_deref(), Some("env"));
        assert_eq!(pick_token(None, Some("env")).as_deref(), Some("env"));
        assert_eq!(pick_token(None, None), None);
        assert_eq!(pick_token(Some(""), Some("")), None);
    }

    #[test]
    fn provider_reports_identity() {
        let provider = CursorProvider::new("claude-4.5-sonnet");
        assert_eq!(provider.name(), "cursor");
        assert_eq!(provider.api(), CURSOR_API_NAME);
        assert_eq!(provider.model_id(), "claude-4.5-sonnet");
        let caps = provider.capabilities();
        assert!(caps.multi_turn && caps.tool_use && !caps.native_tool_wire && caps.streaming);
    }

    #[test]
    fn cursor_streamed_tool_arguments_can_contain_protocol_tags_and_escaped_quotes() {
        let arguments = serde_json::json!({
            "path": "src/例.rs",
            "content": "write </pi_tool_call> then <pi_tool_call> and a quote: \"; slash: \\; 🦀",
            "nested": [{"value": "\\\"</pi_tool_call>"}]
        });
        let envelope = format!(
            "{}{}{}",
            crate::provider::PI_TOOL_CALL_OPEN,
            serde_json::json!({"name": "write", "arguments": arguments}),
            crate::provider::PI_TOOL_CALL_CLOSE,
        );
        let mut state = StreamState::new(Box::pin(stream::empty()), AssistantMessage::default())
            .with_allowed_tools(std::collections::HashSet::from(["write".to_string()]));
        let chars: Vec<char> = envelope.chars().collect();
        for (index, character) in chars.iter().enumerate() {
            state
                .process_frame(&ConnectFrame {
                    end_stream: false,
                    compressed: false,
                    payload: interaction_update(1, &character.to_string()),
                })
                .expect("one-character data frame");
            if index + 1 < chars.len() {
                assert!(
                    state.partial.content.is_empty(),
                    "a JSON string's delimiter cannot finish the call early"
                );
            }
        }
        state
            .process_frame(&ConnectFrame {
                end_stream: true,
                compressed: false,
                payload: b"{}".to_vec(),
            })
            .expect("terminal frame");
        let Some(StreamEvent::Done {
            reason: StopReason::ToolUse,
            message,
        }) = state.pending.back()
        else {
            panic!("expected a complete tool-call turn");
        };
        assert_eq!(message.content.len(), 1);
        let ContentBlock::ToolCall(call) = &message.content[0] else {
            panic!("expected write call");
        };
        assert_eq!(call.name, "write");
        assert_eq!(call.arguments, arguments);
    }

    #[test]
    fn cursor_multi_turn_context_and_split_frame_tool_call_stream() {
        use crate::model::{ToolResultMessage, UserMessage};
        use crate::provider::ToolDef;

        let empty: Pin<Box<dyn Stream<Item = std::io::Result<Vec<u8>>> + Send>> =
            Box::pin(stream::empty());
        let allowed = std::collections::HashSet::from(["read".to_string()]);
        let mut state =
            StreamState::new(empty, AssistantMessage::default()).with_allowed_tools(allowed);

        // Split `<pi_tool_call>` across multiple Connect frames to prove chunk-boundary safety!
        let frames = [
            interaction_update(1, "Checking file... <pi_tool"),
            interaction_update(
                1,
                "_call>{\"id\":\"cur_1\",\"name\":\"read\",\"arguments\":{\"path\":\"Cargo.toml\"}}</pi_tool_",
            ),
            interaction_update(1, "call>"),
            token_delta_message(14),
            checkpoint_message(64),
        ];
        for frame in &frames {
            state
                .process_frame(&ConnectFrame {
                    end_stream: false,
                    compressed: false,
                    payload: frame.clone(),
                })
                .expect("data frame");
        }
        state
            .process_frame(&ConnectFrame {
                end_stream: true,
                compressed: false,
                payload: b"{}".to_vec(),
            })
            .expect("end stream");

        let events: Vec<StreamEvent> = state.pending.drain(..).collect();
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::ToolCallEnd { tool_call, .. }
                if tool_call.id == "cur_1"
                    && tool_call.name == "read"
                    && tool_call.arguments["path"] == "Cargo.toml"
        )));
        let Some(StreamEvent::Done {
            reason: StopReason::ToolUse,
            message: asst1,
        }) = events.last().cloned()
        else {
            panic!("expected StopReason::ToolUse, got {events:?}");
        };
        assert_eq!(asst1.usage.output, 14);
        assert_eq!(asst1.usage.total_tokens, 64);

        // Turn 2: inspect the encoded system and user fields of the next request.
        let ctx2 = Context::owned(
            Some("Base system.".to_string()),
            vec![
                Message::User(UserMessage {
                    content: UserContent::Text("Read Cargo.toml".to_string()),
                    timestamp: 1,
                }),
                Message::assistant(asst1),
                Message::ToolResult(std::sync::Arc::new(ToolResultMessage {
                    tool_call_id: "cur_1".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![ContentBlock::Text(TextContent::new(
                        "[package]\nname = \"pi\"",
                    ))],
                    details: None,
                    is_error: false,
                    timestamp: 2,
                })),
            ],
            vec![ToolDef {
                name: "read".to_string(),
                description: "Read file".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            }],
        );
        let (effective_sys, cont_prompt) =
            build_cursor_turn_context(&ctx2).expect("turn 2 context");
        let bytes = build_run_request("model", effective_sys.as_deref(), &cont_prompt, "c2", "m2")
            .unwrap();
        let run = descend(&bytes, 1).expect("run request");
        let system = read_string(run, 8).expect("system prompt");
        assert_eq!(
            system,
            format!(
                "Base system.\n\n{}",
                crate::provider::format_prompt_tool_instructions(&ctx2.tools)
            )
        );
        let action = descend(run, 2).expect("action");
        let user_action = descend(action, 1).expect("user action");
        let message = descend(user_action, 1).expect("user message");
        let text = read_string(message, 1).expect("user text");
        let payload: serde_json::Value = serde_json::from_str(&text).expect("conversation JSON");
        let history = payload["conversation_history"].as_array().expect("turns");
        assert_eq!(history.len(), 3);
        assert_eq!(history[0]["content"], "Read Cargo.toml");
        assert_eq!(history[1]["role"], "assistant");
        assert_eq!(history[1]["content"][1]["id"], "cur_1");
        assert_eq!(history[1]["content"][1]["arguments"]["path"], "Cargo.toml");
        assert_eq!(
            history[2],
            serde_json::json!({
                "role": "tool", "name": "read", "id": "cur_1", "is_error": false,
                "content": "[package]\nname = \"pi\"",
            })
        );
        let request = payload["request"].as_str().expect("request");
        assert!(request.starts_with("Continue"));
    }
}
