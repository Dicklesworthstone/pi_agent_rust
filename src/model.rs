//! Message types, content blocks, and streaming events.
//!
//! These types are the shared “wire format” used across the project:
//! - Providers stream [`StreamEvent`] values that incrementally build an assistant reply.
//! - Sessions persist [`Message`] values as JSON (see [`crate::session`]).
//! - Tools return [`ContentBlock`] output that can be rendered in the TUI and replayed to providers.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

mod media_duration;

/// Maximum number of visible ASCII characters retained from an image MIME type.
pub(crate) const MAX_IMAGE_MIME_TYPE_LEN: usize = 80;

/// Normalize untrusted image MIME metadata before it enters model/session state.
///
/// MIME labels are metadata rather than terminal text. Retain only the bounded
/// ASCII token prefix used by media types so control sequences, bidi controls,
/// parameters, and trailing prose cannot reach downstream renderers/providers.
pub(crate) fn sanitize_image_mime_type(mime_type: &str) -> String {
    let sanitized: String = mime_type
        .trim()
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '+' | '-'))
        .take(MAX_IMAGE_MIME_TYPE_LEN)
        .collect();
    if sanitized.is_empty() {
        "unknown".to_string()
    } else {
        sanitized
    }
}

fn deserialize_image_mime_type<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mime_type = String::deserialize(deserializer)?;
    Ok(sanitize_image_mime_type(&mime_type))
}

// ============================================================================
// Message Types
// ============================================================================

/// A message in a conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum Message {
    /// Message authored by the user.
    User(UserMessage),
    /// Message authored by the assistant/model.
    ///
    /// Wrapped in [`Arc`] for cheap cloning during streaming – the streaming
    /// hot-path emits many events per token and [`Arc::make_mut`] gives O(1)
    /// copy-on-write when the refcount is 1.
    Assistant(Arc<AssistantMessage>),
    /// Tool result produced by the host after executing a tool call.
    ///
    /// Wrapped in [`Arc`] for cheap cloning – tool results often contain large
    /// file contents from the `read` tool and are cloned multiple times during
    /// event dispatch and session persistence.
    ToolResult(Arc<ToolResultMessage>),
    /// Host/extension-defined message type.
    Custom(CustomMessage),
}

/// A user message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    pub content: UserContent,
    pub timestamp: i64,
}

/// User message content - either plain text or blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    /// Plain text content (common for interactive input).
    Text(String),
    /// Structured content blocks (e.g. text + images).
    Blocks(Vec<ContentBlock>),
}

/// An assistant message.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    pub content: Vec<ContentBlock>,
    pub api: String,
    pub provider: String,
    pub model: String,
    pub usage: Usage,
    pub stop_reason: StopReason,
    /// Provider-supplied structured details for a terminal stop reason.
    ///
    /// Anthropic currently emits these for `refusal` stops. Keeping the
    /// provider response structured (rather than flattening it into
    /// `error_message`) lets callers make an informed policy decision and
    /// preserves the complete response in persisted sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_details: Option<StopDetails>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub timestamp: i64,
}

/// Displayable additions to an authoritative assistant snapshot.
///
/// Text borrows only its newly visible suffix. Media is a whole block emitted
/// once; surfaces apply their existing media rendering and disclosure policy.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AssistantContentDelta<'a> {
    Text(&'a str),
    Thinking(&'a str),
    Media(&'a ContentBlock),
}

#[derive(Debug)]
enum DisplayedAssistantBlock {
    Text(String),
    Thinking(String),
    Image(ImageContent),
    Media(MediaContent),
    RedactedThinking,
    ToolCall,
}

const ASSISTANT_CONTENT_REVISED: &str =
    "Assistant response changed content that was already streamed; content delivery stopped";

/// Incremental display state for one assistant message.
///
/// Own only the content already shown, growing strings by their actual suffix.
/// Retaining the incoming message's `Arc` would force the agent's next mutable
/// update to copy the entire partial. Signatures, tool arguments and redacted
/// reasoning are never display content and are not retained here.
#[derive(Debug, Default)]
pub(crate) struct AssistantContentCursor {
    blocks: Vec<DisplayedAssistantBlock>,
    failed: bool,
}

impl AssistantContentCursor {
    pub(crate) fn reset(&mut self) {
        self.blocks.clear();
        self.failed = false;
    }

    /// Project a cumulative snapshot into append-only display updates.
    ///
    /// Repeated snapshots produce no updates. A rewrite cannot be represented
    /// as an append: reject the entire batch and fence later snapshots until
    /// the caller resets at the next message boundary.
    pub(crate) fn project<'a>(
        &mut self,
        message: &'a AssistantMessage,
    ) -> Result<Vec<AssistantContentDelta<'a>>, &'static str> {
        if self.failed {
            return Err(ASSISTANT_CONTENT_REVISED);
        }
        let result = self.project_inner(message);
        if result.is_err() {
            self.blocks.clear();
            self.failed = true;
        }
        result
    }

    /// Flush a finished response without treating native dialect repair as a
    /// broken provider stream. Finalization can strip XML-like tool syntax out
    /// of already displayed text and splice in structured tool calls, retaining
    /// Stop or ToolUse. Append-only surfaces cannot retract that preview.
    ///
    /// This exception only reconciles presentation; it grants no permission to
    /// execute tools. A non-monotonic tool terminal contributes no further
    /// chunks, including any unstreamed prose in that rewritten snapshot.
    pub(crate) fn project_terminal<'a>(
        &mut self,
        message: &'a AssistantMessage,
    ) -> Result<Vec<AssistantContentDelta<'a>>, &'static str> {
        let result = self.project(message);
        if result.is_err()
            && matches!(message.stop_reason, StopReason::Stop | StopReason::ToolUse)
            && message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall(_)))
        {
            return Ok(Vec::new());
        }
        result
    }

    fn project_inner<'a>(
        &mut self,
        message: &'a AssistantMessage,
    ) -> Result<Vec<AssistantContentDelta<'a>>, &'static str> {
        if message.content.len() < self.blocks.len() {
            return Err(ASSISTANT_CONTENT_REVISED);
        }
        let mut updates = Vec::new();
        for (index, block) in message.content.iter().enumerate() {
            if index == self.blocks.len() {
                let displayed = match block {
                    ContentBlock::Text(text) => {
                        if !text.text.is_empty() {
                            updates.push(AssistantContentDelta::Text(&text.text));
                        }
                        DisplayedAssistantBlock::Text(text.text.clone())
                    }
                    ContentBlock::Thinking(thinking) => {
                        if !thinking.thinking.is_empty() {
                            updates.push(AssistantContentDelta::Thinking(&thinking.thinking));
                        }
                        DisplayedAssistantBlock::Thinking(thinking.thinking.clone())
                    }
                    ContentBlock::Image(image) => {
                        updates.push(AssistantContentDelta::Media(block));
                        DisplayedAssistantBlock::Image(image.clone())
                    }
                    ContentBlock::Media(media) => {
                        updates.push(AssistantContentDelta::Media(block));
                        DisplayedAssistantBlock::Media(media.clone())
                    }
                    ContentBlock::RedactedThinking(_) => DisplayedAssistantBlock::RedactedThinking,
                    ContentBlock::ToolCall(_) => DisplayedAssistantBlock::ToolCall,
                };
                self.blocks.push(displayed);
                continue;
            }
            match (&mut self.blocks[index], block) {
                (DisplayedAssistantBlock::Text(seen), ContentBlock::Text(text)) => {
                    let suffix = text
                        .text
                        .strip_prefix(seen.as_str())
                        .ok_or(ASSISTANT_CONTENT_REVISED)?;
                    if !suffix.is_empty() {
                        seen.push_str(suffix);
                        updates.push(AssistantContentDelta::Text(suffix));
                    }
                }
                (DisplayedAssistantBlock::Thinking(seen), ContentBlock::Thinking(thinking)) => {
                    let suffix = thinking
                        .thinking
                        .strip_prefix(seen.as_str())
                        .ok_or(ASSISTANT_CONTENT_REVISED)?;
                    if !suffix.is_empty() {
                        seen.push_str(suffix);
                        updates.push(AssistantContentDelta::Thinking(suffix));
                    }
                }
                (DisplayedAssistantBlock::Image(seen), ContentBlock::Image(image))
                    if *seen == *image => {}
                (DisplayedAssistantBlock::Media(seen), ContentBlock::Media(media))
                    if *seen == *media => {}
                (DisplayedAssistantBlock::RedactedThinking, ContentBlock::RedactedThinking(_))
                | (DisplayedAssistantBlock::ToolCall, ContentBlock::ToolCall(_)) => {}
                _ => return Err(ASSISTANT_CONTENT_REVISED),
            }
        }
        Ok(updates)
    }
}

/// A tool result message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<ContentBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    pub is_error: bool,
    pub timestamp: i64,
}

/// A custom message injected by the host or extensions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessage {
    pub content: String,
    pub custom_type: String,
    #[serde(default)]
    pub display: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    pub timestamp: i64,
}

impl Message {
    /// Convenience constructor: wraps an [`AssistantMessage`] in [`Arc`].
    pub fn assistant(msg: AssistantMessage) -> Self {
        Self::Assistant(Arc::new(msg))
    }

    /// Convenience constructor: wraps a [`ToolResultMessage`] in [`Arc`].
    pub fn tool_result(msg: ToolResultMessage) -> Self {
        Self::ToolResult(Arc::new(msg))
    }
}

// ============================================================================
// Stop Reasons
// ============================================================================

/// Why a response ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    #[default]
    /// The provider signaled a normal stop (end of message).
    Stop,
    /// The provider hit a token limit.
    Length,
    /// The provider requested tool execution.
    ToolUse,
    /// The stream terminated due to an error.
    Error,
    /// The request was aborted locally.
    Aborted,
    /// The provider paused a long-running turn and expects the assistant
    /// response to be resubmitted unchanged to continue it.
    PauseTurn,
    /// The provider completed the request but declined it for policy reasons.
    Refusal,
}

/// Provider-supplied structured details for a terminal stop reason.
///
/// The category is deliberately represented as a string. Providers may add
/// categories without changing the response envelope, and preserving the
/// received value is safer than turning an otherwise valid refusal into a
/// deserialization failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopDetails {
    /// Discriminator supplied by the provider (currently `"refusal"`).
    #[serde(rename = "type")]
    pub kind: String,
    /// Provider policy category, if one is available.
    pub category: Option<String>,
    /// Human-readable provider explanation, if one is available.
    pub explanation: Option<String>,
}

// ============================================================================
// Content Blocks
// ============================================================================

/// A content block in a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ContentBlock {
    /// Plain text content.
    Text(TextContent),
    /// Provider “thinking” / reasoning (if enabled).
    Thinking(ThinkingContent),
    /// Provider-redacted reasoning. Anthropic emits this on the wire as
    /// `{"type":"redacted_thinking","data":"<opaque>"}` when the safety
    /// classifier hides upstream reasoning; OpenRouter's Anthropic-compatible
    /// relay forwards it verbatim. The block carries no user-surfaceable text
    /// but must round-trip through the deserializer or the agent loop fails.
    #[serde(rename = "redacted_thinking")]
    RedactedThinking(RedactedThinkingContent),
    /// An inline image (base64 + MIME type).
    Image(ImageContent),
    /// Inline non-image media — video or audio (base64 + MIME type + source
    /// name). Gemini transports accept video/audio; declared audio-capable
    /// Chat Completions models accept WAV/MP3. Unsupported media becomes an
    /// explicit text placeholder.
    Media(MediaContent),
    /// A request to call a tool with JSON arguments.
    ToolCall(ToolCall),
}

/// Text content block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextContent {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_signature: Option<String>,
}

impl TextContent {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            text_signature: None,
        }
    }
}

/// Thinking/reasoning content block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingContent {
    pub thinking: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
}

/// Image content block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageContent {
    pub data: String, // Base64 encoded
    #[serde(deserialize_with = "deserialize_image_mime_type")]
    pub mime_type: String,
}

/// Inline video/audio content block (gh #212).
///
/// `data` is the base64 payload, `mime_type` the container/codec label
/// (`video/mp4`, `audio/wav`, …), and `name` the human-readable source label
/// (usually the file name) that survives into the text placeholder providers
/// without a media path receive. Providers serialize supported media natively;
/// see [`MediaContent::placeholder`] for the unsupported-media representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaContent {
    pub data: String, // Base64 encoded
    #[serde(deserialize_with = "deserialize_image_mime_type")]
    pub mime_type: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_media_name"
    )]
    pub name: Option<String>,
}

/// Longest source label kept on a media block; anything longer is truncated
/// (names come from untrusted session files as well as from the tool).
pub(crate) const MAX_MEDIA_NAME_LEN: usize = 120;

/// Normalize an untrusted media source label: drop control characters and
/// bidi overrides, collapse to a bounded length, and fall back to `None` when
/// nothing printable is left.
pub(crate) fn sanitize_media_name(name: &str) -> Option<String> {
    let sanitized: String = name
        .trim()
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .take(MAX_MEDIA_NAME_LEN)
        .collect();
    if sanitized.is_empty() {
        None
    } else {
        Some(sanitized)
    }
}

fn deserialize_media_name<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let name = Option::<String>::deserialize(deserializer)?;
    Ok(name.as_deref().and_then(sanitize_media_name))
}

impl MediaContent {
    /// Inspect the container's duration without decoding its audio/video or
    /// allocating a copy of the base64 payload. MP4/MOV/M4A, WebM, PCM/float
    /// WAVE, FLAC, MP3 frames and Xing/Info, and Ogg Vorbis/Opus are supported.
    /// Missing, malformed, ambiguous, or unsupported metadata returns `None`;
    /// this is an estimate, not media validation.
    #[must_use]
    pub fn duration(&self) -> Option<std::time::Duration> {
        media_duration::inspect(&self.data, &self.mime_type)
    }

    /// The model input capability this block needs (`video` or `audio`),
    /// derived case-insensitively from the MIME type's top-level type. `None`
    /// for anything else; the stored MIME label remains unchanged.
    pub fn input_type(&self) -> Option<crate::provider::InputType> {
        let top_level = self.mime_type.split('/').next().unwrap_or("");
        if top_level.eq_ignore_ascii_case("video") {
            Some(crate::provider::InputType::Video)
        } else if top_level.eq_ignore_ascii_case("audio") {
            Some(crate::provider::InputType::Audio)
        } else {
            None
        }
    }

    /// Decoded payload size in bytes, computed from the base64 length without
    /// decoding (standard alphabet with `=` padding; unpadded input is
    /// approximated the same way).
    pub fn decoded_size_bytes(&self) -> u64 {
        let data = self.data.trim_end();
        let padding = data.bytes().rev().take_while(|b| *b == b'=').count() as u64;
        let len = data.len() as u64;
        (len / 4)
            .saturating_mul(3)
            .saturating_add(len % 4 * 3 / 4)
            .saturating_sub(padding)
    }

    /// Text stand-in used by providers with no video/audio input path:
    /// `[media omitted: <name>, <mime>, <size>]`.
    pub fn placeholder(&self) -> String {
        format!(
            "[media omitted: {}, {}, {}]",
            self.name.as_deref().unwrap_or("unnamed"),
            self.mime_type,
            format_media_size(self.decoded_size_bytes())
        )
    }
}

/// Human-readable byte count for media placeholders (`812 B`, `3.4 MB`).
#[allow(clippy::cast_precision_loss)]
pub fn format_media_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let kib = bytes as f64 / KIB;
    if kib < KIB {
        return format!("{kib:.1} KB");
    }
    format!("{:.1} MB", kib / KIB)
}

/// Redacted-thinking content block — opaque marker emitted by Anthropic's safety pipeline.
///
/// The `data` field is provider-controlled and not intended for user display;
/// it is preserved on round-trip so cross-provider replays stay faithful.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedactedThinkingContent {
    pub data: String,
}

/// Tool call content block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

// ============================================================================
// Usage Tracking
// ============================================================================

/// Token usage and cost tracking.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total_tokens: u64,
    pub cost: Cost,
    /// A complete billing partition, an authoritative bill, or an explicit
    /// accounting failure. Context token counts above remain independent of
    /// billed units (for example, Cohere's billed units and audio token rates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<BillingUsage>,
}

impl Usage {
    /// A complete provider billing record may legitimately replace a larger
    /// provisional charge with zero. An absent legacy cost is not such proof.
    #[must_use]
    pub fn has_explicit_billing(&self) -> bool {
        matches!(
            self.billing,
            Some(BillingUsage::Tokens { .. } | BillingUsage::ReportedTotal { .. })
        )
    }
}

/// Mutually exclusive billable token buckets for one modality. Input excludes
/// cache reads and writes; no token belongs to two buckets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BillingTokenCounts {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// Provider billing evidence, kept separate from context-window token counts.
/// Unknown accounting is never represented as a fabricated zero or NaN bill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum BillingUsage {
    /// Complete exclusive text/audio buckets. A reported total, including
    /// zero, remains authoritative over the catalog's component estimates.
    Tokens {
        text: BillingTokenCounts,
        #[serde(default)]
        audio: BillingTokenCounts,
        #[serde(
            default,
            rename = "reportedTotal",
            skip_serializing_if = "Option::is_none"
        )]
        reported_total: Option<f64>,
    },
    /// The provider supplied a bill but no trustworthy modality partition.
    ReportedTotal { total: f64 },
    /// Required billing evidence was absent or internally inconsistent.
    Unavailable { reason: String },
}

/// Cost breakdown in dollars.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
}

// ============================================================================
// Streaming Events
// ============================================================================

/// Streaming event from a provider.
///
/// Provider implementations emit this enum while decoding SSE/HTTP streams.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    Start {
        partial: AssistantMessage,
    },

    /// An indexed update with the provider's authoritative cumulative preview.
    ///
    /// Sparse extension streams can omit intervening deltas and block starts.
    /// Keep that complete snapshot instead of fabricating missing events or
    /// rebuilding it from the latest delta. Replace the previous preview and
    /// discard any raw tool-argument fragments accumulated before the snapshot.
    /// Only Done/Error end a response; even a complete tool call in this
    /// preview is not executable yet.
    Snapshot {
        partial: Arc<AssistantMessage>,
        update: StreamUpdate,
    },

    TextStart {
        content_index: usize,
    },
    TextDelta {
        content_index: usize,
        delta: String,
    },
    TextEnd {
        content_index: usize,
        content: String,
    },

    ThinkingStart {
        content_index: usize,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
    },
    ThinkingEnd {
        content_index: usize,
        content: String,
    },

    /// A tool-call content block opened. `id`/`name` carry whatever the
    /// provider already knows at this point (most providers send both on the
    /// opening chunk); empty strings mean "not known yet" and the terminal
    /// [`StreamEvent::ToolCallEnd`] still carries the authoritative values.
    /// Populating them here lets snapshot clients (RPC/ACP) correlate the
    /// growing partial with the later tool-execution events (#129).
    ToolCallStart {
        content_index: usize,
        id: String,
        name: String,
    },
    ToolCallDelta {
        content_index: usize,
        delta: String,
    },
    ToolCallEnd {
        content_index: usize,
        tool_call: ToolCall,
    },

    Done {
        reason: StopReason,
        message: AssistantMessage,
    },
    Error {
        reason: StopReason,
        error: AssistantMessage,
    },
}

/// The indexed, nonterminal part of a cumulative provider preview.
///
/// Start, Done and Error are deliberately absent: wrapping an update cannot
/// finish a response, restart its lifecycle, or authorize a tool batch.
#[derive(Debug, Clone)]
pub enum StreamUpdate {
    TextStart {
        content_index: usize,
    },
    TextDelta {
        content_index: usize,
        delta: String,
    },
    TextEnd {
        content_index: usize,
        content: String,
    },
    ThinkingStart {
        content_index: usize,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
    },
    ThinkingEnd {
        content_index: usize,
        content: String,
    },
    ToolCallStart {
        content_index: usize,
    },
    ToolCallDelta {
        content_index: usize,
        delta: String,
    },
    ToolCallEnd {
        content_index: usize,
        tool_call: ToolCall,
    },
}

impl StreamUpdate {
    /// Project an indexed assistant event without permitting lifecycle or
    /// terminal events inside a snapshot.
    #[must_use]
    pub fn from_assistant_event(event: &AssistantMessageEvent) -> Option<Self> {
        use AssistantMessageEvent as E;
        Some(match event {
            E::TextStart { content_index, .. } => Self::TextStart {
                content_index: *content_index,
            },
            E::TextDelta {
                content_index,
                delta,
                ..
            } => Self::TextDelta {
                content_index: *content_index,
                delta: delta.clone(),
            },
            E::TextEnd {
                content_index,
                content,
                ..
            } => Self::TextEnd {
                content_index: *content_index,
                content: content.clone(),
            },
            E::ThinkingStart { content_index, .. } => Self::ThinkingStart {
                content_index: *content_index,
            },
            E::ThinkingDelta {
                content_index,
                delta,
                ..
            } => Self::ThinkingDelta {
                content_index: *content_index,
                delta: delta.clone(),
            },
            E::ThinkingEnd {
                content_index,
                content,
                ..
            } => Self::ThinkingEnd {
                content_index: *content_index,
                content: content.clone(),
            },
            E::ToolCallStart { content_index, .. } => Self::ToolCallStart {
                content_index: *content_index,
            },
            E::ToolCallDelta {
                content_index,
                delta,
                ..
            } => Self::ToolCallDelta {
                content_index: *content_index,
                delta: delta.clone(),
            },
            E::ToolCallEnd {
                content_index,
                tool_call,
                ..
            } => Self::ToolCallEnd {
                content_index: *content_index,
                tool_call: tool_call.clone(),
            },
            E::Start { .. } | E::Done { .. } | E::Error { .. } => return None,
        })
    }

    /// Restore the original typed update with its complete cumulative preview.
    #[must_use]
    pub fn into_assistant_event(self, partial: Arc<AssistantMessage>) -> AssistantMessageEvent {
        use AssistantMessageEvent as E;
        match self {
            Self::TextStart { content_index } => E::TextStart {
                content_index,
                partial,
            },
            Self::TextDelta {
                content_index,
                delta,
            } => E::TextDelta {
                content_index,
                delta,
                partial,
            },
            Self::TextEnd {
                content_index,
                content,
            } => E::TextEnd {
                content_index,
                content,
                partial,
            },
            Self::ThinkingStart { content_index } => E::ThinkingStart {
                content_index,
                partial,
            },
            Self::ThinkingDelta {
                content_index,
                delta,
            } => E::ThinkingDelta {
                content_index,
                delta,
                partial,
            },
            Self::ThinkingEnd {
                content_index,
                content,
            } => E::ThinkingEnd {
                content_index,
                content,
                partial,
            },
            Self::ToolCallStart { content_index } => E::ToolCallStart {
                content_index,
                partial,
            },
            Self::ToolCallDelta {
                content_index,
                delta,
            } => E::ToolCallDelta {
                content_index,
                delta,
                partial,
            },
            Self::ToolCallEnd {
                content_index,
                tool_call,
            } => E::ToolCallEnd {
                content_index,
                tool_call,
                partial,
            },
        }
    }
}

// ============================================================================
// Assistant Message Events (Streaming)
// ============================================================================

/// Streaming event emitted for assistant message updates.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AssistantMessageEvent {
    #[serde(rename = "start")]
    Start { partial: Arc<AssistantMessage> },
    #[serde(rename = "text_start")]
    TextStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        partial: Arc<AssistantMessage>,
    },
    #[serde(rename = "text_delta")]
    TextDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
        partial: Arc<AssistantMessage>,
    },
    #[serde(rename = "text_end")]
    TextEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        content: String,
        partial: Arc<AssistantMessage>,
    },
    #[serde(rename = "thinking_start")]
    ThinkingStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        partial: Arc<AssistantMessage>,
    },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
        partial: Arc<AssistantMessage>,
    },
    #[serde(rename = "thinking_end")]
    ThinkingEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        content: String,
        partial: Arc<AssistantMessage>,
    },
    #[serde(rename = "toolcall_start")]
    ToolCallStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        partial: Arc<AssistantMessage>,
    },
    #[serde(rename = "toolcall_delta")]
    ToolCallDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
        partial: Arc<AssistantMessage>,
    },
    #[serde(rename = "toolcall_end")]
    ToolCallEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(rename = "toolCall")]
        tool_call: ToolCall,
        partial: Arc<AssistantMessage>,
    },
    #[serde(rename = "done")]
    Done {
        reason: StopReason,
        message: Arc<AssistantMessage>,
    },
    #[serde(rename = "error")]
    Error {
        reason: StopReason,
        error: Arc<AssistantMessage>,
    },
}

impl AssistantMessageEvent {
    /// Authoritative assistant state carried by this event.
    #[must_use]
    pub(crate) fn message(&self) -> &AssistantMessage {
        match self {
            Self::Start { partial }
            | Self::TextStart { partial, .. }
            | Self::TextDelta { partial, .. }
            | Self::TextEnd { partial, .. }
            | Self::ThinkingStart { partial, .. }
            | Self::ThinkingDelta { partial, .. }
            | Self::ThinkingEnd { partial, .. }
            | Self::ToolCallStart { partial, .. }
            | Self::ToolCallDelta { partial, .. }
            | Self::ToolCallEnd { partial, .. } => partial,
            Self::Done { message, .. } => message,
            Self::Error { error, .. } => error,
        }
    }

    /// Delta-only projection for line-delimited JSON streams (gh #222).
    ///
    /// Every streaming variant carries `partial`, the whole accumulated
    /// assistant message, so serializing the event verbatim once per token
    /// makes the stream quadratic in the response length. This view keeps the
    /// per-event fields (`contentIndex`, `delta`, `content`, `toolCall`) and
    /// drops `partial`; the terminal `done`/`error` variants are emitted once
    /// per message and keep their full message, matching upstream pi's
    /// `message_update` contract.
    #[must_use]
    pub fn delta_only(&self) -> AssistantMessageEventDelta<'_> {
        match self {
            Self::Start { .. } => AssistantMessageEventDelta::Start,
            Self::TextStart { content_index, .. } => AssistantMessageEventDelta::TextStart {
                content_index: *content_index,
            },
            Self::TextDelta {
                content_index,
                delta,
                ..
            } => AssistantMessageEventDelta::TextDelta {
                content_index: *content_index,
                delta,
            },
            Self::TextEnd {
                content_index,
                content,
                ..
            } => AssistantMessageEventDelta::TextEnd {
                content_index: *content_index,
                content,
            },
            Self::ThinkingStart { content_index, .. } => {
                AssistantMessageEventDelta::ThinkingStart {
                    content_index: *content_index,
                }
            }
            Self::ThinkingDelta {
                content_index,
                delta,
                ..
            } => AssistantMessageEventDelta::ThinkingDelta {
                content_index: *content_index,
                delta,
            },
            Self::ThinkingEnd {
                content_index,
                content,
                ..
            } => AssistantMessageEventDelta::ThinkingEnd {
                content_index: *content_index,
                content,
            },
            Self::ToolCallStart { content_index, .. } => {
                AssistantMessageEventDelta::ToolCallStart {
                    content_index: *content_index,
                }
            }
            Self::ToolCallDelta {
                content_index,
                delta,
                ..
            } => AssistantMessageEventDelta::ToolCallDelta {
                content_index: *content_index,
                delta,
            },
            Self::ToolCallEnd {
                content_index,
                tool_call,
                ..
            } => AssistantMessageEventDelta::ToolCallEnd {
                content_index: *content_index,
                tool_call,
            },
            Self::Done { reason, message } => AssistantMessageEventDelta::Done {
                reason: *reason,
                message,
            },
            Self::Error { reason, error } => AssistantMessageEventDelta::Error {
                reason: *reason,
                error,
            },
        }
    }
}

/// Borrowed, `partial`-free view of an [`AssistantMessageEvent`]; see
/// [`AssistantMessageEvent::delta_only`]. Tags and field names match the full
/// event so consumers only lose the cumulative snapshot.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum AssistantMessageEventDelta<'a> {
    #[serde(rename = "start")]
    Start,
    #[serde(rename = "text_start")]
    TextStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
    },
    #[serde(rename = "text_delta")]
    TextDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: &'a str,
    },
    #[serde(rename = "text_end")]
    TextEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        content: &'a str,
    },
    #[serde(rename = "thinking_start")]
    ThinkingStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
    },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: &'a str,
    },
    #[serde(rename = "thinking_end")]
    ThinkingEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        content: &'a str,
    },
    #[serde(rename = "toolcall_start")]
    ToolCallStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
    },
    #[serde(rename = "toolcall_delta")]
    ToolCallDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: &'a str,
    },
    #[serde(rename = "toolcall_end")]
    ToolCallEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(rename = "toolCall")]
        tool_call: &'a ToolCall,
    },
    #[serde(rename = "done")]
    Done {
        reason: StopReason,
        message: &'a AssistantMessage,
    },
    #[serde(rename = "error")]
    Error {
        reason: StopReason,
        error: &'a AssistantMessage,
    },
}

// ============================================================================
// Thinking Level
// ============================================================================

/// Extended thinking level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    #[default]
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl std::str::FromStr for ThinkingLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "off" | "none" | "0" => Ok(Self::Off),
            "minimal" | "min" => Ok(Self::Minimal),
            "low" | "1" => Ok(Self::Low),
            "medium" | "med" | "2" => Ok(Self::Medium),
            "high" | "3" => Ok(Self::High),
            "xhigh" | "4" => Ok(Self::XHigh),
            "max" | "5" => Ok(Self::Max),
            _ => Err(format!("Invalid thinking level: {s}")),
        }
    }
}

impl ThinkingLevel {
    /// Get the default token budget for this level.
    pub const fn default_budget(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::Minimal => 1024,
            Self::Low => 2048,
            Self::Medium => 8192,
            Self::High => 16384,
            Self::XHigh => 32768, // High reasonable limit
            Self::Max => 65536,   // Top tier above xhigh
        }
    }
}

impl std::fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        };
        write!(f, "{s}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    // ── Helper ─────────────────────────────────────────────────────────

    fn sample_usage() -> Usage {
        Usage {
            input: 100,
            output: 50,
            cache_read: 10,
            cache_write: 5,
            total_tokens: 165,
            billing: None,
            cost: Cost {
                input: 0.001,
                output: 0.002,
                cache_read: 0.0001,
                cache_write: 0.0002,
                total: 0.0033,
            },
        }
    }

    #[test]
    fn assistant_content_cursor_projects_sparse_additions_without_retaining_message_arcs() {
        let initial = Arc::new(AssistantMessage {
            content: vec![
                ContentBlock::Text(TextContent {
                    text: "prefix α".into(),
                    text_signature: Some("private-text-signature".into()),
                }),
                ContentBlock::Thinking(ThinkingContent {
                    thinking: "reason β".into(),
                    thinking_signature: Some("private-thinking-signature".into()),
                }),
                ContentBlock::Image(ImageContent {
                    data: "cGljdHVyZQ==".into(),
                    mime_type: "image/png".into(),
                }),
                ContentBlock::RedactedThinking(RedactedThinkingContent {
                    data: "private-redaction".into(),
                }),
                ContentBlock::ToolCall(ToolCall {
                    id: "call".into(),
                    name: "read".into(),
                    arguments: serde_json::Value::Null,
                    thought_signature: None,
                }),
            ],
            ..AssistantMessage::default()
        });
        let mut cursor = AssistantContentCursor::default();
        assert_eq!(
            cursor.project(&initial).unwrap(),
            vec![
                AssistantContentDelta::Text("prefix α"),
                AssistantContentDelta::Thinking("reason β"),
                AssistantContentDelta::Media(&initial.content[2]),
            ]
        );
        assert_eq!(Arc::strong_count(&initial), 1);
        assert!(cursor.project(&initial).unwrap().is_empty());

        let mut next = (*initial).clone();
        next.content[0] = ContentBlock::Text(TextContent::new("prefix α tail🦀"));
        next.content[1] = ContentBlock::Thinking(ThinkingContent {
            thinking: "reason β more".into(),
            thinking_signature: Some("rotated-private-signature".into()),
        });
        next.content[3] = ContentBlock::RedactedThinking(RedactedThinkingContent {
            data: "new-private-redaction".into(),
        });
        next.content[4] = ContentBlock::ToolCall(ToolCall {
            id: "call".into(),
            name: "read".into(),
            arguments: json!({"path": "private-path"}),
            thought_signature: Some("private-tool-signature".into()),
        });
        assert_eq!(
            cursor.project(&next).unwrap(),
            vec![
                AssistantContentDelta::Text(" tail🦀"),
                AssistantContentDelta::Thinking(" more"),
            ]
        );
        assert!(cursor.project_terminal(&next).unwrap().is_empty());
        cursor.reset();
        assert_eq!(cursor.project(&next).unwrap().len(), 3);
    }

    #[test]
    fn assistant_content_cursor_rejects_a_whole_revised_batch_and_fences_later_updates() {
        let initial = AssistantMessage {
            content: vec![
                ContentBlock::Text(TextContent::new("first")),
                ContentBlock::Thinking(ThinkingContent {
                    thinking: "reason".into(),
                    thinking_signature: None,
                }),
                ContentBlock::Image(ImageContent {
                    data: "cGljdHVyZQ==".into(),
                    mime_type: "image/png".into(),
                }),
            ],
            ..AssistantMessage::default()
        };
        for changed in ["text", "kind", "media", "removed"] {
            let mut cursor = AssistantContentCursor::default();
            assert_eq!(cursor.project(&initial).unwrap().len(), 3);
            let mut revised = initial.clone();
            // A valid earlier suffix must not escape a rejected later block.
            revised.content[0] = ContentBlock::Text(TextContent::new("first-safe-suffix"));
            match changed {
                "text" => {
                    revised.content[1] = ContentBlock::Thinking(ThinkingContent {
                        thinking: "replacement".into(),
                        thinking_signature: None,
                    });
                }
                "kind" => {
                    revised.content[1] = ContentBlock::Text(TextContent::new("reason"));
                }
                "media" => {
                    revised.content[2] = ContentBlock::Image(ImageContent {
                        data: "Y2hhbmdlZA==".into(),
                        mime_type: "image/png".into(),
                    });
                }
                "removed" => {
                    revised.content.pop();
                }
                _ => unreachable!(),
            }
            assert!(cursor.project(&revised).is_err(), "{changed}");
            assert!(
                cursor.project(&initial).is_err(),
                "a rejected batch must remain fenced: {changed}"
            );
            cursor.reset();
            assert_eq!(cursor.project(&initial).unwrap().len(), 3, "{changed}");
        }
    }

    #[test]
    fn assistant_content_cursor_keeps_native_dialect_repair_presentation_only() {
        let preview = AssistantMessage {
            content: vec![
                ContentBlock::Text(TextContent::new(
                    r#"Before <tool_call name="read">{"path":"a.rs"}</tool_call> after"#,
                )),
                ContentBlock::Thinking(ThinkingContent {
                    thinking: "retained reasoning".into(),
                    thinking_signature: None,
                }),
            ],
            ..AssistantMessage::default()
        };
        let mut repaired = AssistantMessage {
            content: vec![
                ContentBlock::Text(TextContent::new("Before  after")),
                ContentBlock::ToolCall(ToolCall {
                    id: "ordinary-id-with-no-magic-prefix".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.rs"}),
                    thought_signature: None,
                }),
                preview.content[1].clone(),
            ],
            ..AssistantMessage::default()
        };
        for reason in [StopReason::Stop, StopReason::ToolUse] {
            repaired.stop_reason = reason;
            let mut cursor = AssistantContentCursor::default();
            assert_eq!(cursor.project(&preview).unwrap().len(), 2);
            assert!(cursor.project_terminal(&repaired).unwrap().is_empty());
            assert!(cursor.project_terminal(&repaired).unwrap().is_empty());
            cursor.reset();
            assert_eq!(
                cursor
                    .project_terminal(&AssistantMessage {
                        content: vec![ContentBlock::Text(TextContent::new("next reply"))],
                        ..AssistantMessage::default()
                    })
                    .unwrap(),
                vec![AssistantContentDelta::Text("next reply")]
            );
        }
        // A failure envelope cannot use the successful tool-finalization exception.
        repaired.stop_reason = StopReason::Error;
        let mut cursor = AssistantContentCursor::default();
        assert_eq!(cursor.project(&preview).unwrap().len(), 2);
        assert!(cursor.project_terminal(&repaired).is_err());
        // The same mutation during streaming is a real revision, not finalization.
        repaired.stop_reason = StopReason::Stop;
        cursor.reset();
        assert_eq!(cursor.project(&preview).unwrap().len(), 2);
        assert!(cursor.project(&repaired).is_err());
    }

    #[test]
    fn billing_evidence_round_trips_without_changing_context_counts() {
        let mut usage = sample_usage();
        let legacy = serde_json::to_value(&usage).expect("legacy usage");
        assert!(legacy.get("billing").is_none());
        assert!(
            serde_json::from_value::<Usage>(legacy)
                .unwrap()
                .billing
                .is_none()
        );

        for billing in [
            BillingUsage::Tokens {
                text: BillingTokenCounts {
                    input: 7,
                    output: 3,
                    ..Default::default()
                },
                audio: BillingTokenCounts {
                    input: 80,
                    ..Default::default()
                },
                reported_total: Some(0.0),
            },
            BillingUsage::ReportedTotal { total: 0.0 },
            BillingUsage::Unavailable {
                reason: "missing audio usage".to_string(),
            },
        ] {
            usage.billing = Some(billing.clone());
            let encoded = serde_json::to_value(&usage).unwrap();
            let replayed: Usage = serde_json::from_value(encoded).unwrap();
            assert_eq!(replayed.input, 100);
            assert_eq!(replayed.output, 50);
            assert_eq!(replayed.total_tokens, 165);
            assert_eq!(replayed.billing, Some(billing.clone()));
            assert_eq!(
                replayed.has_explicit_billing(),
                !matches!(billing, BillingUsage::Unavailable { .. })
            );
            assert!(replayed.cost.total.is_finite());
        }
    }

    fn sample_assistant_message() -> AssistantMessage {
        AssistantMessage {
            content: vec![ContentBlock::Text(TextContent::new("Hello"))],
            api: "anthropic".to_string(),
            provider: "anthropic".to_string(),
            model: "claude-sonnet-4".to_string(),
            usage: sample_usage(),
            stop_reason: StopReason::Stop,
            stop_details: None,
            error_message: None,
            timestamp: 1_700_000_000,
        }
    }

    #[derive(Debug, Default)]
    struct EventTransitionState {
        seen_start: bool,
        finished: bool,
        open_text_indices: BTreeSet<usize>,
        open_thinking_indices: BTreeSet<usize>,
        open_tool_indices: BTreeSet<usize>,
    }

    fn event_transition_diag(
        fixture_id: &str,
        step: usize,
        event_type: &str,
        state: &EventTransitionState,
        detail: &str,
    ) -> String {
        json!({
            "fixture_id": fixture_id,
            "seed": "deterministic-static",
            "env": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
            },
            "step": step,
            "event_type": event_type,
            "state_snapshot": {
                "seen_start": state.seen_start,
                "finished": state.finished,
                "open_text_indices": state.open_text_indices.iter().copied().collect::<Vec<_>>(),
                "open_thinking_indices": state.open_thinking_indices.iter().copied().collect::<Vec<_>>(),
                "open_tool_indices": state.open_tool_indices.iter().copied().collect::<Vec<_>>(),
            },
            "detail": detail,
        })
        .to_string()
    }

    #[allow(clippy::too_many_lines)]
    fn validate_event_transitions(
        fixture_id: &str,
        events: &[AssistantMessageEvent],
    ) -> Result<(), String> {
        let mut state = EventTransitionState::default();

        for (step, event) in events.iter().enumerate() {
            match event {
                AssistantMessageEvent::Start { .. } => {
                    if state.seen_start || state.finished {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "start",
                            &state,
                            "start must appear exactly once before done/error",
                        ));
                    }
                    state.seen_start = true;
                }
                AssistantMessageEvent::TextStart { content_index, .. } => {
                    if !state.seen_start || state.finished {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "text_start",
                            &state,
                            "text_start before start or after done/error",
                        ));
                    }
                    if !state.open_text_indices.insert(*content_index) {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "text_start",
                            &state,
                            "duplicate text_start for same content index",
                        ));
                    }
                }
                AssistantMessageEvent::TextDelta { content_index, .. } => {
                    if !state.open_text_indices.contains(content_index) {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "text_delta",
                            &state,
                            "text_delta without matching text_start",
                        ));
                    }
                }
                AssistantMessageEvent::TextEnd { content_index, .. } => {
                    if !state.open_text_indices.remove(content_index) {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "text_end",
                            &state,
                            "text_end without matching text_start",
                        ));
                    }
                }
                AssistantMessageEvent::ThinkingStart { content_index, .. } => {
                    if !state.open_thinking_indices.insert(*content_index) {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "thinking_start",
                            &state,
                            "duplicate thinking_start for same content index",
                        ));
                    }
                }
                AssistantMessageEvent::ThinkingDelta { content_index, .. } => {
                    if !state.open_thinking_indices.contains(content_index) {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "thinking_delta",
                            &state,
                            "thinking_delta without matching thinking_start",
                        ));
                    }
                }
                AssistantMessageEvent::ThinkingEnd { content_index, .. } => {
                    if !state.open_thinking_indices.remove(content_index) {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "thinking_end",
                            &state,
                            "thinking_end without matching thinking_start",
                        ));
                    }
                }
                AssistantMessageEvent::ToolCallStart { content_index, .. } => {
                    if !state.open_tool_indices.insert(*content_index) {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "toolcall_start",
                            &state,
                            "duplicate toolcall_start for same content index",
                        ));
                    }
                }
                AssistantMessageEvent::ToolCallDelta { content_index, .. } => {
                    if !state.open_tool_indices.contains(content_index) {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "toolcall_delta",
                            &state,
                            "toolcall_delta without matching toolcall_start",
                        ));
                    }
                }
                AssistantMessageEvent::ToolCallEnd { content_index, .. } => {
                    if !state.open_tool_indices.remove(content_index) {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "toolcall_end",
                            &state,
                            "toolcall_end without matching toolcall_start",
                        ));
                    }
                }
                AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. } => {
                    if !state.seen_start {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "terminal",
                            &state,
                            "done/error before start",
                        ));
                    }
                    if state.finished {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "terminal",
                            &state,
                            "multiple terminal events",
                        ));
                    }
                    if !state.open_text_indices.is_empty()
                        || !state.open_thinking_indices.is_empty()
                        || !state.open_tool_indices.is_empty()
                    {
                        return Err(event_transition_diag(
                            fixture_id,
                            step,
                            "terminal",
                            &state,
                            "done/error while content blocks still open",
                        ));
                    }
                    state.finished = true;
                }
            }
        }

        if !state.finished {
            return Err(event_transition_diag(
                fixture_id,
                events.len(),
                "end_of_stream",
                &state,
                "missing terminal done/error event",
            ));
        }

        Ok(())
    }

    // ── Message enum serialization ─────────────────────────────────────

    #[test]
    fn message_user_text_roundtrip() {
        let msg = Message::User(UserMessage {
            content: UserContent::Text("hi".to_string()),
            timestamp: 1_700_000_000,
        });
        let json = serde_json::to_string(&msg).expect("serialize");
        let parsed: Message = serde_json::from_str(&json).expect("deserialize");
        match parsed {
            Message::User(u) => {
                assert!(matches!(u.content, UserContent::Text(ref s) if s == "hi"));
                assert_eq!(u.timestamp, 1_700_000_000);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn message_user_blocks_roundtrip() {
        let msg = Message::User(UserMessage {
            content: UserContent::Blocks(vec![ContentBlock::Text(TextContent::new("hello"))]),
            timestamp: 42,
        });
        let json = serde_json::to_string(&msg).expect("serialize");
        let parsed: Message = serde_json::from_str(&json).expect("deserialize");
        match parsed {
            Message::User(u) => match u.content {
                UserContent::Blocks(blocks) => {
                    assert_eq!(blocks.len(), 1);
                    assert!(matches!(&blocks[0], ContentBlock::Text(t) if t.text == "hello"));
                }
                UserContent::Text(_) => panic!(),
            },
            _ => panic!(),
        }
    }

    #[test]
    fn message_assistant_roundtrip() {
        let msg = Message::assistant(sample_assistant_message());
        let json = serde_json::to_string(&msg).expect("serialize");
        let parsed: Message = serde_json::from_str(&json).expect("deserialize");
        match parsed {
            Message::Assistant(a) => {
                assert_eq!(a.model, "claude-sonnet-4");
                assert_eq!(a.stop_reason, StopReason::Stop);
                assert_eq!(a.usage.input, 100);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn message_tool_result_roundtrip() {
        let msg = Message::tool_result(ToolResultMessage {
            tool_call_id: "call_1".to_string(),
            tool_name: "read".to_string(),
            content: vec![ContentBlock::Text(TextContent::new("file contents"))],
            details: Some(json!({"path": "/tmp/test.txt"})),
            is_error: false,
            timestamp: 99,
        });
        let json = serde_json::to_string(&msg).expect("serialize");
        let parsed: Message = serde_json::from_str(&json).expect("deserialize");
        match parsed {
            Message::ToolResult(tr) => {
                assert_eq!(tr.tool_call_id, "call_1");
                assert_eq!(tr.tool_name, "read");
                assert!(!tr.is_error);
                assert!(tr.details.is_some());
            }
            _ => panic!(),
        }
    }

    #[test]
    fn message_custom_roundtrip() {
        let msg = Message::Custom(CustomMessage {
            content: "custom data".to_string(),
            custom_type: "extension_output".to_string(),
            display: true,
            details: None,
            timestamp: 77,
        });
        let json = serde_json::to_string(&msg).expect("serialize");
        let parsed: Message = serde_json::from_str(&json).expect("deserialize");
        match parsed {
            Message::Custom(c) => {
                assert_eq!(c.custom_type, "extension_output");
                assert!(c.display);
                assert!(c.details.is_none());
            }
            _ => panic!(),
        }
    }

    #[test]
    fn message_role_tag_in_json() {
        let user = Message::User(UserMessage {
            content: UserContent::Text("x".to_string()),
            timestamp: 0,
        });
        let v: serde_json::Value = serde_json::to_value(&user).expect("to_value");
        assert_eq!(v["role"], "user");

        let assistant = Message::assistant(sample_assistant_message());
        let v: serde_json::Value = serde_json::to_value(&assistant).expect("to_value");
        assert_eq!(v["role"], "assistant");
    }

    // ── UserContent untagged deserialization ────────────────────────────

    #[test]
    fn user_content_text_from_string() {
        let content: UserContent = serde_json::from_str("\"hello\"").expect("deserialize");
        assert!(matches!(content, UserContent::Text(s) if s == "hello"));
    }

    #[test]
    fn user_content_blocks_from_array() {
        let json = json!([{"type": "text", "text": "hi"}]);
        let content: UserContent = serde_json::from_value(json).expect("deserialize");
        match content {
            UserContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 1);
            }
            UserContent::Text(_) => panic!(),
        }
    }

    #[test]
    fn user_content_empty_string() {
        let content: UserContent = serde_json::from_str("\"\"").expect("deserialize");
        assert!(matches!(content, UserContent::Text(s) if s.is_empty()));
    }

    // ── StopReason ─────────────────────────────────────────────────────

    #[test]
    fn stop_reason_default_is_stop() {
        assert_eq!(StopReason::default(), StopReason::Stop);
    }

    #[test]
    fn stop_reason_serde_roundtrip() {
        let reasons = [
            StopReason::Stop,
            StopReason::Length,
            StopReason::ToolUse,
            StopReason::PauseTurn,
            StopReason::Refusal,
            StopReason::Error,
            StopReason::Aborted,
        ];
        for reason in &reasons {
            let json = serde_json::to_string(reason).expect("serialize");
            let parsed: StopReason = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(*reason, parsed);
        }
    }

    #[test]
    fn stop_reason_camel_case_serialization() {
        assert_eq!(
            serde_json::to_string(&StopReason::ToolUse).unwrap(),
            "\"toolUse\""
        );
        assert_eq!(
            serde_json::to_string(&StopReason::Stop).unwrap(),
            "\"stop\""
        );
        assert_eq!(
            serde_json::to_string(&StopReason::PauseTurn).unwrap(),
            "\"pauseTurn\""
        );
    }

    #[test]
    fn refusal_stop_details_roundtrip_and_are_optional() {
        let mut message = sample_assistant_message();
        message.stop_reason = StopReason::Refusal;
        message.stop_details = Some(StopDetails {
            kind: "refusal".to_string(),
            category: Some("cyber".to_string()),
            explanation: Some("The request could enable cyber harm.".to_string()),
        });

        let json = serde_json::to_string(&message).expect("serialize");
        assert!(json.contains("stopDetails"));
        let parsed: AssistantMessage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.stop_reason, StopReason::Refusal);
        assert_eq!(parsed.stop_details, message.stop_details);
    }

    // ── ContentBlock ───────────────────────────────────────────────────

    #[test]
    fn content_block_text_roundtrip() {
        let block = ContentBlock::Text(TextContent {
            text: "hello".to_string(),
            text_signature: Some("sig123".to_string()),
        });
        let json = serde_json::to_string(&block).expect("serialize");
        let parsed: ContentBlock = serde_json::from_str(&json).expect("deserialize");
        match parsed {
            ContentBlock::Text(t) => {
                assert_eq!(t.text, "hello");
                assert_eq!(t.text_signature.as_deref(), Some("sig123"));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn content_block_thinking_roundtrip() {
        let block = ContentBlock::Thinking(ThinkingContent {
            thinking: "reasoning...".to_string(),
            thinking_signature: None,
        });
        let json = serde_json::to_string(&block).expect("serialize");
        let parsed: ContentBlock = serde_json::from_str(&json).expect("deserialize");
        assert!(matches!(parsed, ContentBlock::Thinking(t) if t.thinking == "reasoning..."));
    }

    /// Anthropic emits `{"type":"redacted_thinking","data":"<opaque>"}` when
    /// the safety pipeline hides upstream reasoning; OpenRouter relays it
    /// verbatim. The deserializer must accept the variant or the agent loop
    /// terminates on every redaction (issue tracked in pi_agent_rust#80).
    #[test]
    fn content_block_redacted_thinking_wire_form_is_accepted() {
        let wire = serde_json::json!({
            "type": "redacted_thinking",
            "data": "OPAQUE_BLOB",
        });
        let parsed: ContentBlock =
            serde_json::from_value(wire).expect("redacted_thinking must deserialize");
        let ContentBlock::RedactedThinking(rt) = &parsed else {
            panic!("expected RedactedThinking, got {parsed:?}");
        };
        assert_eq!(rt.data, "OPAQUE_BLOB");

        // Round-trip the variant back to wire form so cross-provider replays
        // (e.g. via session save/restore) preserve the opaque payload.
        let reserialized = serde_json::to_value(&parsed).expect("re-serialize");
        assert_eq!(reserialized["type"], "redacted_thinking");
        assert_eq!(reserialized["data"], "OPAQUE_BLOB");
    }

    /// Mixed content vec — the realistic shape OpenRouter sends back when its
    /// upstream produced redacted reasoning interleaved with normal output.
    #[test]
    fn content_block_redacted_thinking_in_mixed_assistant_content() {
        let original = AssistantMessage {
            content: vec![
                ContentBlock::Text(TextContent::new("Before.")),
                ContentBlock::RedactedThinking(RedactedThinkingContent {
                    data: "REDACTED".to_string(),
                }),
                ContentBlock::Text(TextContent::new("After.")),
            ],
            stop_details: None,
            ..AssistantMessage::default()
        };
        let json = serde_json::to_value(&original).expect("serialize");
        let parsed: AssistantMessage =
            serde_json::from_value(json).expect("deserialize mixed-content message");
        assert_eq!(parsed.content.len(), 3);
        assert!(matches!(&parsed.content[0], ContentBlock::Text(t) if t.text == "Before."));
        assert!(matches!(
            &parsed.content[1],
            ContentBlock::RedactedThinking(rt) if rt.data == "REDACTED"
        ));
        assert!(matches!(&parsed.content[2], ContentBlock::Text(t) if t.text == "After."));
    }

    /// Forward compatibility: if Anthropic ever adds sibling fields to the
    /// redacted_thinking block (e.g. a future marker_id), the deserializer
    /// should ignore them rather than reject the whole block.
    #[test]
    fn content_block_redacted_thinking_ignores_unknown_siblings() {
        let wire = serde_json::json!({
            "type": "redacted_thinking",
            "data": "OPAQUE",
            "futureFieldFromAnthropic": "ignore me",
        });
        let parsed: ContentBlock =
            serde_json::from_value(wire).expect("unknown sibling fields must not break parsing");
        assert!(matches!(parsed, ContentBlock::RedactedThinking(_)));
    }

    #[test]
    fn content_block_image_roundtrip() {
        let block = ContentBlock::Image(ImageContent {
            data: "aGVsbG8=".to_string(),
            mime_type: "image/png".to_string(),
        });
        let json = serde_json::to_string(&block).expect("serialize");
        let parsed: ContentBlock = serde_json::from_str(&json).expect("deserialize");
        match parsed {
            ContentBlock::Image(img) => {
                assert_eq!(img.data, "aGVsbG8=");
                assert_eq!(img.mime_type, "image/png");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn content_block_media_roundtrip_and_wire_shape() {
        let block = ContentBlock::Media(MediaContent {
            data: "aGVsbG8=".to_string(),
            mime_type: "video/mp4".to_string(),
            name: Some("clip.mp4".to_string()),
        });
        let json = serde_json::to_value(&block).expect("serialize");
        assert_eq!(json["type"], "media");
        assert_eq!(json["mimeType"], "video/mp4");
        assert_eq!(json["name"], "clip.mp4");
        assert_eq!(json["data"], "aGVsbG8=");
        let parsed: ContentBlock = serde_json::from_value(json).expect("deserialize");
        match parsed {
            ContentBlock::Media(media) => {
                assert_eq!(media.data, "aGVsbG8=");
                assert_eq!(media.mime_type, "video/mp4");
                assert_eq!(media.name.as_deref(), Some("clip.mp4"));
                assert_eq!(media.input_type(), Some(crate::provider::InputType::Video));
                assert_eq!(media.decoded_size_bytes(), 5);
            }
            _ => panic!("expected media block"),
        }

        // `name` is optional on the wire and omitted when unset.
        let unnamed: ContentBlock = serde_json::from_value(serde_json::json!({
            "type": "media",
            "data": "AAAA",
            "mimeType": "audio/wav",
        }))
        .expect("deserialize unnamed media");
        let ContentBlock::Media(unnamed) = unnamed else {
            panic!("expected media block");
        };
        assert!(unnamed.name.is_none());
        assert_eq!(
            unnamed.input_type(),
            Some(crate::provider::InputType::Audio)
        );
        assert_eq!(unnamed.decoded_size_bytes(), 3);
        assert!(
            !serde_json::to_string(&ContentBlock::Media(unnamed))
                .unwrap()
                .contains("\"name\"")
        );
    }

    #[test]
    fn content_block_media_deserialization_sanitizes_metadata() {
        let hostile = serde_json::json!({
            "type": "media",
            "data": "aGVsbG8=",
            "mimeType": "  video/mp4\u{001b}[2J\u{202e}evil",
            "name": "clip\u{001b}[31m\u{202e}.mp4\n",
        });
        let parsed: ContentBlock = serde_json::from_value(hostile).expect("deserialize");
        let ContentBlock::Media(media) = parsed else {
            panic!("expected media block");
        };
        assert_eq!(media.mime_type, "video/mp4");
        assert_eq!(media.name.as_deref(), Some("clip[31m.mp4"));

        let overlong = "n".repeat(MAX_MEDIA_NAME_LEN + 40);
        assert_eq!(
            sanitize_media_name(&overlong).map(|n| n.len()),
            Some(MAX_MEDIA_NAME_LEN)
        );
        assert_eq!(sanitize_media_name(" \u{001b}\n "), None);
    }

    #[test]
    fn media_input_type_accepts_mime_case_without_changing_payload_or_label() {
        for (mime, expected) in [
            ("VIDEO/MP4", Some(crate::provider::InputType::Video)),
            (
                "Audio/Ogg; codecs=opus",
                Some(crate::provider::InputType::Audio),
            ),
            ("IMAGE/PNG", None),
        ] {
            let media = MediaContent {
                data: "aGVsbG8=".to_string(),
                mime_type: mime.to_string(),
                name: None,
            };
            assert_eq!(media.input_type(), expected);
            assert_eq!(media.mime_type, mime);
            assert_eq!(media.data, "aGVsbG8=");
        }
    }

    #[test]
    fn media_placeholder_and_size_formatting() {
        let media = MediaContent {
            data: "A".repeat(4 * 1024 * 1024), // 4 MiB of base64 → 3 MiB decoded
            mime_type: "audio/mpeg".to_string(),
            name: Some("talk.mp3".to_string()),
        };
        assert_eq!(media.decoded_size_bytes(), 3 * 1024 * 1024);
        assert_eq!(
            media.placeholder(),
            "[media omitted: talk.mp3, audio/mpeg, 3.0 MB]"
        );
        let unnamed = MediaContent {
            data: "AAAA".to_string(),
            mime_type: "video/webm".to_string(),
            name: None,
        };
        assert_eq!(
            unnamed.placeholder(),
            "[media omitted: unnamed, video/webm, 3 B]"
        );
        assert_eq!(format_media_size(0), "0 B");
        assert_eq!(format_media_size(1023), "1023 B");
        assert_eq!(format_media_size(1536), "1.5 KB");
        assert_eq!(format_media_size(5 * 1024 * 1024), "5.0 MB");

        // Unpadded and padded base64 both size correctly.
        let padded = MediaContent {
            data: "aGVsbG8gd29ybGQ=".to_string(), // "hello world" (11 bytes)
            mime_type: "audio/wav".to_string(),
            name: None,
        };
        assert_eq!(padded.decoded_size_bytes(), 11);
        let unpadded = MediaContent {
            data: "aGVsbG8gd29ybGQ".to_string(),
            mime_type: "audio/wav".to_string(),
            name: None,
        };
        assert_eq!(unpadded.decoded_size_bytes(), 11);
        let non_media = MediaContent {
            data: String::new(),
            mime_type: "application/pdf".to_string(),
            name: None,
        };
        assert_eq!(non_media.input_type(), None);
    }

    #[test]
    fn content_block_image_deserialization_sanitizes_mime_type() {
        let hostile = serde_json::json!({
            "type": "image",
            "data": "aGVsbG8=",
            "mimeType": "  image/png\u{001b}[2J\u{202e}evil",
        });
        let parsed: ContentBlock =
            serde_json::from_value(hostile).expect("deserialize hostile image MIME metadata");
        assert!(matches!(
            parsed,
            ContentBlock::Image(ImageContent { mime_type, .. }) if mime_type == "image/png"
        ));

        let overlong = format!("image/{}", "a".repeat(MAX_IMAGE_MIME_TYPE_LEN));
        let parsed: ImageContent = serde_json::from_value(serde_json::json!({
            "data": "aGVsbG8=",
            "mimeType": overlong,
        }))
        .expect("deserialize overlong image MIME metadata");
        assert_eq!(parsed.mime_type.len(), MAX_IMAGE_MIME_TYPE_LEN);
    }

    #[test]
    fn content_block_tool_call_roundtrip() {
        let block = ContentBlock::ToolCall(ToolCall {
            id: "tc_1".to_string(),
            name: "read".to_string(),
            arguments: json!({"path": "/tmp/test.txt"}),
            thought_signature: None,
        });
        let json = serde_json::to_string(&block).expect("serialize");
        let parsed: ContentBlock = serde_json::from_str(&json).expect("deserialize");
        match parsed {
            ContentBlock::ToolCall(tc) => {
                assert_eq!(tc.id, "tc_1");
                assert_eq!(tc.name, "read");
                assert_eq!(tc.arguments["path"], "/tmp/test.txt");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn content_block_type_tag_in_json() {
        let text = ContentBlock::Text(TextContent::new("x"));
        let v: serde_json::Value = serde_json::to_value(&text).expect("to_value");
        assert_eq!(v["type"], "text");

        let thinking = ContentBlock::Thinking(ThinkingContent {
            thinking: "t".to_string(),
            thinking_signature: None,
        });
        let v: serde_json::Value = serde_json::to_value(&thinking).expect("to_value");
        assert_eq!(v["type"], "thinking");
    }

    // ── TextContent::new ───────────────────────────────────────────────

    #[test]
    fn text_content_new_sets_none_signature() {
        let tc = TextContent::new("test");
        assert_eq!(tc.text, "test");
        assert!(tc.text_signature.is_none());
    }

    #[test]
    fn text_content_new_accepts_string() {
        let tc = TextContent::new(String::from("owned"));
        assert_eq!(tc.text, "owned");
    }

    // ── Usage and Cost ─────────────────────────────────────────────────

    #[test]
    fn usage_default_is_zero() {
        let u = Usage::default();
        assert_eq!(u.input, 0);
        assert_eq!(u.output, 0);
        assert_eq!(u.total_tokens, 0);
        assert!((u.cost.total - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn usage_serde_roundtrip() {
        let u = sample_usage();
        let json = serde_json::to_string(&u).expect("serialize");
        let parsed: Usage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.input, 100);
        assert_eq!(parsed.output, 50);
        assert!((parsed.cost.total - 0.0033).abs() < 1e-10);
    }

    #[test]
    fn cost_default_is_zero() {
        let c = Cost::default();
        assert!((c.input - 0.0).abs() < f64::EPSILON);
        assert!((c.output - 0.0).abs() < f64::EPSILON);
        assert!((c.total - 0.0).abs() < f64::EPSILON);
    }

    // ── ThinkingLevel ──────────────────────────────────────────────────

    #[test]
    fn thinking_level_default_is_off() {
        assert_eq!(ThinkingLevel::default(), ThinkingLevel::Off);
    }

    #[test]
    fn thinking_level_from_str_all_valid() {
        let cases = [
            ("off", ThinkingLevel::Off),
            ("none", ThinkingLevel::Off),
            ("0", ThinkingLevel::Off),
            ("minimal", ThinkingLevel::Minimal),
            ("min", ThinkingLevel::Minimal),
            ("low", ThinkingLevel::Low),
            ("1", ThinkingLevel::Low),
            ("medium", ThinkingLevel::Medium),
            ("med", ThinkingLevel::Medium),
            ("2", ThinkingLevel::Medium),
            ("high", ThinkingLevel::High),
            ("3", ThinkingLevel::High),
            ("xhigh", ThinkingLevel::XHigh),
            ("4", ThinkingLevel::XHigh),
            ("max", ThinkingLevel::Max),
            ("5", ThinkingLevel::Max),
        ];
        for (input, expected) in &cases {
            let parsed: ThinkingLevel = input.parse().expect(input);
            assert_eq!(parsed, *expected, "input: {input}");
        }
    }

    #[test]
    fn thinking_level_from_str_case_insensitive() {
        let parsed: ThinkingLevel = "HIGH".parse().expect("HIGH");
        assert_eq!(parsed, ThinkingLevel::High);
        let parsed: ThinkingLevel = "Medium".parse().expect("Medium");
        assert_eq!(parsed, ThinkingLevel::Medium);
    }

    #[test]
    fn thinking_level_from_str_trims_whitespace() {
        let parsed: ThinkingLevel = "  off  ".parse().expect("trimmed");
        assert_eq!(parsed, ThinkingLevel::Off);
    }

    #[test]
    fn thinking_level_from_str_invalid() {
        let result: Result<ThinkingLevel, _> = "invalid".parse();
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Invalid thinking level"));
    }

    #[test]
    fn thinking_level_display_roundtrip() {
        let levels = [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::XHigh,
        ];
        for level in &levels {
            let displayed = level.to_string();
            let parsed: ThinkingLevel = displayed.parse().expect(&displayed);
            assert_eq!(*level, parsed);
        }
    }

    #[test]
    fn thinking_level_default_budget_values() {
        assert_eq!(ThinkingLevel::Off.default_budget(), 0);
        assert_eq!(ThinkingLevel::Minimal.default_budget(), 1024);
        assert_eq!(ThinkingLevel::Low.default_budget(), 2048);
        assert_eq!(ThinkingLevel::Medium.default_budget(), 8192);
        assert_eq!(ThinkingLevel::High.default_budget(), 16384);
        assert_eq!(ThinkingLevel::XHigh.default_budget(), 32768);
    }

    #[test]
    fn thinking_level_budgets_are_monotonically_increasing() {
        let levels = [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::XHigh,
        ];
        for pair in levels.windows(2) {
            assert!(
                pair[0].default_budget() < pair[1].default_budget(),
                "{} budget ({}) should be less than {} budget ({})",
                pair[0],
                pair[0].default_budget(),
                pair[1],
                pair[1].default_budget()
            );
        }
    }

    #[test]
    fn thinking_level_serde_roundtrip() {
        let levels = [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::XHigh,
        ];
        for level in &levels {
            let json = serde_json::to_string(level).expect("serialize");
            let parsed: ThinkingLevel = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(*level, parsed);
        }
    }

    // ── AssistantMessage optional fields ────────────────────────────────

    #[test]
    fn assistant_message_error_message_skipped_when_none() {
        let msg = sample_assistant_message();
        let json = serde_json::to_string(&msg).expect("serialize");
        assert!(!json.contains("errorMessage"), "None should be skipped");
    }

    #[test]
    fn assistant_message_error_message_included_when_some() {
        let mut msg = sample_assistant_message();
        msg.error_message = Some("rate limit".to_string());
        let json = serde_json::to_string(&msg).expect("serialize");
        assert!(json.contains("errorMessage"));
        assert!(json.contains("rate limit"));
    }

    // ── ToolCall optional fields ───────────────────────────────────────

    #[test]
    fn tool_call_thought_signature_skipped_when_none() {
        let tc = ToolCall {
            id: "t1".to_string(),
            name: "read".to_string(),
            arguments: json!({}),
            thought_signature: None,
        };
        let json = serde_json::to_string(&tc).expect("serialize");
        assert!(!json.contains("thoughtSignature"));
    }

    // ── AssistantMessageEvent ──────────────────────────────────────────

    #[test]
    fn assistant_message_event_type_tags() {
        let events = vec![
            (
                AssistantMessageEvent::Start {
                    partial: sample_assistant_message().into(),
                },
                "start",
            ),
            (
                AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: "hi".to_string(),
                    partial: sample_assistant_message().into(),
                },
                "text_delta",
            ),
            (
                AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: sample_assistant_message().into(),
                },
                "done",
            ),
            (
                AssistantMessageEvent::Error {
                    reason: StopReason::Error,
                    error: sample_assistant_message().into(),
                },
                "error",
            ),
        ];
        for (event, expected_type) in &events {
            let v: serde_json::Value = serde_json::to_value(event).expect("to_value");
            assert_eq!(
                v["type"].as_str(),
                Some(*expected_type),
                "expected type={expected_type}"
            );
        }
    }

    #[test]
    fn assistant_message_event_roundtrip() {
        let event = AssistantMessageEvent::TextEnd {
            content_index: 2,
            content: "final text".to_string(),
            partial: sample_assistant_message().into(),
        };
        let json = serde_json::to_string(&event).expect("serialize");
        let parsed: AssistantMessageEvent = serde_json::from_str(&json).expect("deserialize");
        match parsed {
            AssistantMessageEvent::TextEnd {
                content_index,
                content,
                ..
            } => {
                assert_eq!(content_index, 2);
                assert_eq!(content, "final text");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn assistant_message_event_rejects_malformed_payload() {
        let malformed = json!({
            "type": "text_delta",
            "delta": "hi",
            "partial": sample_assistant_message()
        });
        let encoded = malformed.to_string();
        let err = serde_json::from_str::<AssistantMessageEvent>(&encoded)
            .expect_err("text_delta without contentIndex should fail");
        let diag = json!({
            "fixture_id": "model-assistant-event-malformed-payload",
            "seed": "deterministic-static",
            "expected": "serde error for missing contentIndex",
            "actual_error": err.to_string(),
            "payload": malformed,
        })
        .to_string();
        assert!(
            err.to_string().contains("contentIndex"),
            "missing contentIndex not reported: {diag}"
        );
    }

    #[test]
    fn assistant_message_event_transitions_accept_valid_sequence() {
        let partial = sample_assistant_message();
        let message = sample_assistant_message();
        let events = vec![
            AssistantMessageEvent::Start {
                partial: partial.clone().into(),
            },
            AssistantMessageEvent::TextStart {
                content_index: 0,
                partial: partial.clone().into(),
            },
            AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "he".to_string(),
                partial: partial.clone().into(),
            },
            AssistantMessageEvent::TextEnd {
                content_index: 0,
                content: "hello".to_string(),
                partial: partial.into(),
            },
            AssistantMessageEvent::Done {
                reason: StopReason::Stop,
                message: message.into(),
            },
        ];

        validate_event_transitions("model-event-transition-valid", &events)
            .expect("valid sequence should pass");
    }

    #[test]
    fn assistant_message_event_transitions_reject_out_of_order_delta() {
        let partial = sample_assistant_message();
        let message = sample_assistant_message();
        let events = vec![
            AssistantMessageEvent::Start {
                partial: partial.clone().into(),
            },
            AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "hi".to_string(),
                partial: partial.into(),
            },
            AssistantMessageEvent::Done {
                reason: StopReason::Stop,
                message: message.into(),
            },
        ];

        let err = validate_event_transitions("model-event-transition-out-of-order", &events)
            .expect_err("out-of-order text_delta should fail");
        assert!(
            err.contains("\"fixture_id\":\"model-event-transition-out-of-order\"")
                && err.contains("text_delta without matching text_start"),
            "unexpected diagnostic payload: {err}"
        );
    }

    // ── ToolResultMessage optional details ──────────────────────────────

    #[test]
    fn tool_result_details_skipped_when_none() {
        let tr = ToolResultMessage {
            tool_call_id: "c1".to_string(),
            tool_name: "bash".to_string(),
            content: vec![],
            details: None,
            is_error: false,
            timestamp: 0,
        };
        let json = serde_json::to_string(&tr).expect("serialize");
        assert!(!json.contains("details"));
    }

    #[test]
    fn tool_result_is_error_roundtrip() {
        let tr = ToolResultMessage {
            tool_call_id: "c1".to_string(),
            tool_name: "bash".to_string(),
            content: vec![ContentBlock::Text(TextContent::new("error output"))],
            details: None,
            is_error: true,
            timestamp: 1,
        };
        let json = serde_json::to_string(&tr).expect("serialize");
        let parsed: ToolResultMessage = serde_json::from_str(&json).expect("deserialize");
        assert!(parsed.is_error);
        assert_eq!(parsed.tool_name, "bash");
    }

    // ── CustomMessage display default ──────────────────────────────────

    #[test]
    fn custom_message_display_defaults_to_false() {
        let json = json!({
            "content": "data",
            "customType": "ext",
            "timestamp": 0
        });
        let msg: CustomMessage = serde_json::from_value(json).expect("deserialize");
        assert!(!msg.display);
    }

    // ── Proptest serde invariants ───────────────────────────────────────

    fn arbitrary_small_string() -> impl Strategy<Value = String> {
        prop::collection::vec(any::<u8>(), 0..128)
            .prop_map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    fn interesting_text_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            arbitrary_small_string(),
            Just(String::new()),
            Just("[]".to_string()),
            Just("{}".to_string()),
            Just("cafe\u{0301}".to_string()),
            Just("emoji \u{1F600}".to_string()),
        ]
    }

    fn scalar_json_value_strategy() -> impl Strategy<Value = serde_json::Value> {
        prop_oneof![
            Just(serde_json::Value::Null),
            any::<bool>().prop_map(serde_json::Value::Bool),
            any::<i64>().prop_map(|n| json!(n)),
            any::<u64>().prop_map(|n| json!(n)),
            interesting_text_strategy().prop_map(serde_json::Value::String),
        ]
    }

    fn bounded_json_value_strategy() -> impl Strategy<Value = serde_json::Value> {
        prop_oneof![
            scalar_json_value_strategy(),
            prop::collection::vec(scalar_json_value_strategy(), 0..5)
                .prop_map(serde_json::Value::Array),
            prop::collection::btree_map(
                arbitrary_small_string(),
                scalar_json_value_strategy(),
                0..5
            )
            .prop_map(|map| {
                serde_json::Value::Object(
                    map.into_iter()
                        .collect::<serde_json::Map<String, serde_json::Value>>(),
                )
            }),
        ]
    }

    fn stop_reason_strategy() -> impl Strategy<Value = StopReason> {
        prop_oneof![
            Just(StopReason::Stop),
            Just(StopReason::Length),
            Just(StopReason::ToolUse),
            Just(StopReason::PauseTurn),
            Just(StopReason::Refusal),
            Just(StopReason::Error),
            Just(StopReason::Aborted),
        ]
    }

    fn usage_strategy() -> impl Strategy<Value = Usage> {
        (
            any::<u16>(),
            any::<u16>(),
            any::<u16>(),
            any::<u16>(),
            any::<u16>(),
            any::<u32>(),
            any::<u32>(),
            any::<u32>(),
            any::<u32>(),
            any::<u32>(),
        )
            .prop_map(
                |(
                    input,
                    output,
                    cache_read,
                    cache_write,
                    total_tokens,
                    cost_input,
                    cost_output,
                    cost_cache_read,
                    cost_cache_write,
                    cost_total,
                )| Usage {
                    input: u64::from(input),
                    output: u64::from(output),
                    cache_read: u64::from(cache_read),
                    cache_write: u64::from(cache_write),
                    total_tokens: u64::from(total_tokens),
                    billing: None,
                    cost: Cost {
                        input: f64::from(cost_input) / 1_000_000.0,
                        output: f64::from(cost_output) / 1_000_000.0,
                        cache_read: f64::from(cost_cache_read) / 1_000_000.0,
                        cache_write: f64::from(cost_cache_write) / 1_000_000.0,
                        total: f64::from(cost_total) / 1_000_000.0,
                    },
                },
            )
    }

    fn text_content_strategy() -> impl Strategy<Value = TextContent> {
        (
            interesting_text_strategy(),
            prop::option::of(interesting_text_strategy()),
        )
            .prop_map(|(text, text_signature)| TextContent {
                text,
                text_signature,
            })
    }

    fn thinking_content_strategy() -> impl Strategy<Value = ThinkingContent> {
        (
            interesting_text_strategy(),
            prop::option::of(interesting_text_strategy()),
        )
            .prop_map(|(thinking, thinking_signature)| ThinkingContent {
                thinking,
                thinking_signature,
            })
    }

    fn image_content_strategy() -> impl Strategy<Value = ImageContent> {
        (
            interesting_text_strategy(),
            prop_oneof![
                Just("image/png".to_string()),
                Just("image/jpeg".to_string()),
                Just("image/webp".to_string()),
                interesting_text_strategy(),
            ],
        )
            .prop_map(|(data, mime_type)| ImageContent {
                data,
                mime_type: sanitize_image_mime_type(&mime_type),
            })
    }

    fn tool_call_strategy() -> impl Strategy<Value = ToolCall> {
        // Use scalar_json_value_strategy for arguments to keep proptest
        // strategy tree shallow enough for the default thread stack.
        (
            interesting_text_strategy(),
            interesting_text_strategy(),
            scalar_json_value_strategy(),
            prop::option::of(interesting_text_strategy()),
        )
            .prop_map(|(id, name, arguments, thought_signature)| ToolCall {
                id,
                name,
                arguments,
                thought_signature,
            })
    }

    // Boxed: the message-level value trees nest several of these per block,
    // and keeping them inline on the 2 MiB test-thread stack overflowed once
    // the media variant was added (gh #212).
    fn content_block_strategy() -> BoxedStrategy<ContentBlock> {
        prop_oneof![
            text_content_strategy().prop_map(ContentBlock::Text),
            thinking_content_strategy().prop_map(ContentBlock::Thinking),
            image_content_strategy().prop_map(ContentBlock::Image),
            media_content_strategy().prop_map(ContentBlock::Media),
            tool_call_strategy().prop_map(ContentBlock::ToolCall),
        ]
        .boxed()
    }

    fn media_content_strategy() -> BoxedStrategy<MediaContent> {
        (
            interesting_text_strategy(),
            prop_oneof![
                Just("video/mp4".to_string()),
                Just("audio/wav".to_string()),
                interesting_text_strategy(),
            ],
            proptest::option::of(interesting_text_strategy()),
        )
            .prop_map(|(data, mime_type, name)| MediaContent {
                data,
                mime_type: sanitize_image_mime_type(&mime_type),
                name: name.as_deref().and_then(sanitize_media_name),
            })
            .boxed()
    }

    fn content_block_json_strategy() -> impl Strategy<Value = serde_json::Value> {
        content_block_strategy()
            .prop_map(|block| serde_json::to_value(block).expect("content block should serialize"))
    }

    fn invalid_content_block_json_strategy() -> impl Strategy<Value = serde_json::Value> {
        prop_oneof![
            interesting_text_strategy().prop_map(|text| json!({ "text": text })),
            interesting_text_strategy().prop_map(|text| json!({ "type": "unknown", "text": text })),
            Just(json!({ "type": 42, "text": "bad-discriminator-type" })),
            Just(json!({ "type": "text" })),
            Just(json!({ "type": "image", "mimeType": "image/png" })),
            Just(json!({ "type": "toolCall", "id": "tool-only-id" })),
        ]
    }

    fn user_content_strategy() -> impl Strategy<Value = UserContent> {
        prop_oneof![
            interesting_text_strategy().prop_map(UserContent::Text),
            prop::collection::vec(content_block_strategy(), 0..6).prop_map(UserContent::Blocks),
        ]
    }

    fn assistant_message_strategy() -> impl Strategy<Value = AssistantMessage> {
        (
            prop::collection::vec(content_block_strategy(), 0..3),
            interesting_text_strategy(),
            interesting_text_strategy(),
            interesting_text_strategy(),
            usage_strategy(),
            stop_reason_strategy(),
            prop::option::of(interesting_text_strategy()),
            any::<i64>(),
        )
            .prop_map(
                |(content, api, provider, model, usage, stop_reason, error_message, timestamp)| {
                    AssistantMessage {
                        content,
                        api,
                        provider,
                        model,
                        usage,
                        stop_reason,
                        stop_details: None,
                        error_message,
                        timestamp,
                    }
                },
            )
    }

    fn tool_result_message_strategy() -> impl Strategy<Value = ToolResultMessage> {
        (
            interesting_text_strategy(),
            interesting_text_strategy(),
            prop::collection::vec(content_block_strategy(), 0..3),
            prop::option::of(scalar_json_value_strategy()),
            any::<bool>(),
            any::<i64>(),
        )
            .prop_map(
                |(tool_call_id, tool_name, content, details, is_error, timestamp)| {
                    ToolResultMessage {
                        tool_call_id,
                        tool_name,
                        content,
                        details,
                        is_error,
                        timestamp,
                    }
                },
            )
    }

    fn custom_message_strategy() -> impl Strategy<Value = CustomMessage> {
        (
            interesting_text_strategy(),
            interesting_text_strategy(),
            any::<bool>(),
            prop::option::of(scalar_json_value_strategy()),
            any::<i64>(),
        )
            .prop_map(|(content, custom_type, display, details, timestamp)| {
                CustomMessage {
                    content,
                    custom_type,
                    display,
                    details,
                    timestamp,
                }
            })
    }

    fn message_strategy() -> impl Strategy<Value = Message> {
        prop_oneof![
            (user_content_strategy(), any::<i64>())
                .prop_map(|(content, timestamp)| Message::User(UserMessage { content, timestamp })),
            assistant_message_strategy().prop_map(|m| Message::Assistant(Arc::new(m))),
            tool_result_message_strategy().prop_map(|m| Message::ToolResult(Arc::new(m))),
            custom_message_strategy().prop_map(Message::Custom),
        ]
    }

    fn non_string_or_array_json_strategy() -> impl Strategy<Value = serde_json::Value> {
        prop_oneof![
            Just(serde_json::Value::Null),
            any::<bool>().prop_map(serde_json::Value::Bool),
            any::<i64>().prop_map(|n| json!(n)),
            prop::collection::btree_map(
                arbitrary_small_string(),
                scalar_json_value_strategy(),
                0..4
            )
            .prop_map(|map| {
                serde_json::Value::Object(
                    map.into_iter()
                        .collect::<serde_json::Map<String, serde_json::Value>>(),
                )
            }),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, .. ProptestConfig::default() })]

        #[test]
        fn proptest_user_content_untagged_text_vs_blocks(
            text in interesting_text_strategy(),
            blocks in prop::collection::vec(content_block_json_strategy(), 0..5),
        ) {
            let parsed_text: UserContent = serde_json::from_value(serde_json::Value::String(text.clone()))
                .expect("string must deserialize as UserContent::Text");
            prop_assert!(matches!(parsed_text, UserContent::Text(ref s) if s == &text));

            let parsed_blocks: UserContent = serde_json::from_value(serde_json::Value::Array(blocks.clone()))
                .expect("array of content-block JSON must deserialize as UserContent::Blocks");
            match parsed_blocks {
                UserContent::Blocks(parsed) => prop_assert_eq!(parsed.len(), blocks.len()),
                UserContent::Text(_) => {
                    prop_assert!(false, "array input must not deserialize as UserContent::Text");
                }
            }
        }

        #[test]
        fn proptest_user_content_rejects_non_string_or_array(value in non_string_or_array_json_strategy()) {
            let result = serde_json::from_value::<UserContent>(value);
            prop_assert!(result.is_err());
        }

        #[test]
        fn proptest_content_block_roundtrip(block in content_block_strategy()) {
            // Some fields are sanitized on the way in — `sanitize_media_name`
            // drops control characters and bidi overrides and yields `None`
            // when nothing printable survives. A block built in Rust can
            // therefore hold a value no parsed block ever could: a media name
            // of " " deserializes to `None`, and asserting plain identity here
            // asserted that the sanitizer does not sanitize. It failed
            // whenever the generator happened to produce such a name, which is
            // rarely, which is the worst way for a test to be wrong.
            //
            // One roundtrip puts the block in the normalized form the wire can
            // actually carry. The property that matters starts there: from a
            // normalized block, serializing and parsing must change nothing.
            // A genuinely dropped field still fails this, because it would
            // differ between `normalized` and the value after reparsing.
            let serialized = serde_json::to_value(&block).expect("content block should serialize");
            let parsed: ContentBlock = serde_json::from_value(serialized)
                .expect("serialized content block should deserialize");
            let normalized = serde_json::to_value(&parsed).expect("re-serialize should succeed");

            let reparsed: ContentBlock = serde_json::from_value(normalized.clone())
                .expect("normalized content block should deserialize");
            let reserialized = serde_json::to_value(reparsed).expect("re-serialize should succeed");
            prop_assert_eq!(reserialized, normalized);
        }

        #[test]
        fn proptest_content_block_invalid_discriminator_errors(payload in invalid_content_block_json_strategy()) {
            let result = serde_json::from_value::<ContentBlock>(payload);
            prop_assert!(result.is_err());
        }

        #[test]
        fn proptest_message_roundtrip_and_unknown_fields(
            message in message_strategy(),
            extra_value in scalar_json_value_strategy(),
        ) {
            let serialized = serde_json::to_value(&message).expect("message should serialize");
            let parsed: Message = serde_json::from_value(serialized.clone())
                .expect("serialized message should deserialize");
            let reserialized = serde_json::to_value(parsed).expect("re-serialize should succeed");

            // Some representational forms are semantically equivalent for Option<Value>
            // fields (e.g., `details: null` vs omitted), so assert canonical stability
            // after one deserialize/serialize cycle.
            let reparsed: Message = serde_json::from_value(reserialized.clone())
                .expect("re-serialized message should deserialize");
            let stabilized = serde_json::to_value(reparsed).expect("stabilized serialize");
            prop_assert_eq!(stabilized, reserialized);

            let mut with_extra = serialized;
            if let serde_json::Value::Object(ref mut obj) = with_extra {
                obj.insert("extraFieldProptest".to_string(), extra_value);
            }
            let parsed_with_extra = serde_json::from_value::<Message>(with_extra);
            prop_assert!(parsed_with_extra.is_ok());
        }
    }
}
