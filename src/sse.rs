//! Server-Sent Events (SSE) parser for asupersync HTTP client.
//!
//! Implements the SSE protocol (text/event-stream) on top of asupersync's
//! HTTP client for streaming LLM responses.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};

const MAX_EVENT_DATA_BYTES: usize = 100 * 1024 * 1024;
const MAX_BUFFER_SIZE: usize = 10 * 1024 * 1024;
const MAX_CHUNKS_PER_POLL: usize = 64;
const MAX_PARSE_STEPS_PER_POLL: usize = 128;
// Yield between lines after this much input. A complete line is indivisible:
// splitting it here would change the parser's existing large-data behavior.
const TARGET_BYTES_PER_POLL: usize = 64 * 1024;

/// Local parser failures must not masquerade as an upstream `event: error`.
/// The byte-stream adapter turns these into terminal I/O errors; the direct
/// parser API emits one diagnostic event and then refuses further input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SseParseError {
    EventDataLimit,
    BufferLimit,
}

impl SseParseError {
    const fn message(self) -> &'static str {
        match self {
            Self::EventDataLimit => "SSE event data limit exceeded",
            Self::BufferLimit => "SSE buffer limit exceeded",
        }
    }

    fn into_io_error(self) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidData, self.message())
    }

    fn into_event(self) -> SseEvent {
        SseEvent {
            event: Cow::Borrowed("error"),
            data: self.message().to_string(),
            ..SseEvent::default()
        }
    }
}

/// A parsed SSE event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// Event type (from "event:" field, defaults to "message").
    pub event: Cow<'static, str>,
    /// Event data (from "data:" field(s), joined with newlines).
    pub data: String,
    /// Last event ID (from "id:" field).
    pub id: Option<String>,
    /// Whether this event itself contained an `id:` field. The SSE protocol
    /// carries the last ID forward to later events, so consumers that use IDs
    /// as replay checkpoints must distinguish an explicit checkpoint from an
    /// inherited value.
    pub id_was_explicit: bool,
    /// Retry interval hint in milliseconds (from "retry:" field).
    pub retry: Option<u64>,
}

impl Default for SseEvent {
    fn default() -> Self {
        Self {
            event: Cow::Borrowed("message"),
            data: String::new(),
            id: None,
            id_was_explicit: false,
            retry: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ChunkPrefix {
    /// The first nonempty input may begin with a UTF-8 BOM.
    StreamStart,
    /// CR ended the last line. A leading LF belongs to that terminator.
    AfterCr,
    Ordinary,
}

/// Parser state for SSE stream.
#[derive(Debug)]
pub struct SseParser {
    buffer: String,
    current: SseEvent,
    has_data: bool,
    prefix: ChunkPrefix,
    /// Per-event data accumulation cap in bytes.
    max_event_data_bytes: usize,
    /// A local limit failure poisons the parser until a new one is created.
    failed: bool,
}

impl Default for SseParser {
    fn default() -> Self {
        Self {
            buffer: String::new(),
            current: SseEvent::default(),
            has_data: false,
            prefix: ChunkPrefix::StreamStart,
            max_event_data_bytes: MAX_EVENT_DATA_BYTES,
            failed: false,
        }
    }
}

impl SseParser {
    /// Create a new SSE parser.
    pub fn new() -> Self {
        Self::default()
    }

    /// Latest valid reconnection hint, including retry-only control frames
    /// that do not dispatch an event.
    #[must_use]
    pub(crate) fn retry_interval_ms(&self) -> Option<u64> {
        self.current.retry
    }

    /// Create a parser with a custom per-event data cap (for testing).
    #[cfg(test)]
    fn with_max_event_data_bytes(limit: usize) -> Self {
        Self {
            max_event_data_bytes: limit,
            ..Self::default()
        }
    }

    /// Intern common SSE event type names to avoid per-event String allocation.
    /// LLM streaming APIs use a fixed set of event types; matching them to
    /// `Cow::Borrowed` static strings eliminates one allocation per event.
    #[inline]
    fn intern_event_type(value: &str) -> Cow<'static, str> {
        match value {
            // Anthropic streaming events
            "message" => Cow::Borrowed("message"),
            "message_start" => Cow::Borrowed("message_start"),
            "message_stop" => Cow::Borrowed("message_stop"),
            "message_delta" => Cow::Borrowed("message_delta"),
            "content_block_start" => Cow::Borrowed("content_block_start"),
            "content_block_delta" => Cow::Borrowed("content_block_delta"),
            "content_block_stop" => Cow::Borrowed("content_block_stop"),
            // OpenAI Responses API streaming events
            "response.completed" => Cow::Borrowed("response.completed"),
            "response.done" => Cow::Borrowed("response.done"),
            "response.failed" => Cow::Borrowed("response.failed"),
            "response.incomplete" => Cow::Borrowed("response.incomplete"),
            "response.output_text.delta" => Cow::Borrowed("response.output_text.delta"),
            "response.output_text.done" => Cow::Borrowed("response.output_text.done"),
            "response.output_item.added" => Cow::Borrowed("response.output_item.added"),
            "response.output_item.done" => Cow::Borrowed("response.output_item.done"),
            "response.content_part.done" => Cow::Borrowed("response.content_part.done"),
            "response.function_call_arguments.delta" => {
                Cow::Borrowed("response.function_call_arguments.delta")
            }
            "response.reasoning_text.delta" => Cow::Borrowed("response.reasoning_text.delta"),
            "response.reasoning_text.done" => Cow::Borrowed("response.reasoning_text.done"),
            "response.reasoning_summary_text.delta" => {
                Cow::Borrowed("response.reasoning_summary_text.delta")
            }
            "response.reasoning_summary_text.done" => {
                Cow::Borrowed("response.reasoning_summary_text.done")
            }
            "response.reasoning_summary_part.done" => {
                Cow::Borrowed("response.reasoning_summary_part.done")
            }
            "response.created" => Cow::Borrowed("response.created"),
            // Common shared events
            "ping" => Cow::Borrowed("ping"),
            "error" => Cow::Borrowed("error"),
            _ => Cow::Owned(value.to_string()),
        }
    }

    #[inline]
    fn append_data_line(
        current: &mut SseEvent,
        value: &str,
        has_data: &mut bool,
        max_event_data_bytes: usize,
    ) -> Result<(), SseParseError> {
        let projected_len = current
            .data
            .len()
            .saturating_add(value.len())
            .saturating_add(1);
        if projected_len > max_event_data_bytes {
            // Dropping only this line can turn tool arguments into different
            // valid JSON or a truncated response into a completion event.
            // Reject the entire frame and all later input instead.
            return Err(SseParseError::EventDataLimit);
        }
        current.data.push_str(value);
        current.data.push('\n');
        *has_data = true;
        Ok(())
    }

    #[inline]
    fn parse_retry(value: &str) -> Option<u64> {
        if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
            value.parse().ok()
        } else {
            None
        }
    }

    /// Process a single line of SSE data.
    fn process_line(
        line: &str,
        current: &mut SseEvent,
        has_data: &mut bool,
        max_event_data_bytes: usize,
    ) -> Result<(), SseParseError> {
        // Complete metadata lines must not bypass the incomplete-line cap.
        // Check before allocating an event name or a replay ID, which is also
        // carried forward to subsequent events. Data has its own event budget.
        if line.len() > MAX_BUFFER_SIZE && (line.starts_with("id:") || line.starts_with("event:")) {
            return Err(SseParseError::BufferLimit);
        }
        if let Some(rest) = line.strip_prefix(':') {
            // Comment line - ignore (but could be used for keep-alive)
            let _ = rest;
        } else if let Some((field, value)) = line.split_once(':') {
            // Field: value
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => current.event = Self::intern_event_type(value),
                "data" => Self::append_data_line(current, value, has_data, max_event_data_bytes)?,
                "id" if !value.contains('\0') => {
                    current.id = Some(value.to_string());
                    current.id_was_explicit = true;
                }
                "retry" => {
                    // Invalid fields are ignored; they must not erase a
                    // previously accepted reconnection delay.
                    if let Some(retry) = Self::parse_retry(value) {
                        current.retry = Some(retry);
                    }
                }
                _ => {} // Unknown field - ignore
            }
        } else {
            // Field with no value
            match line {
                "event" => current.event = Cow::Borrowed(""),
                "data" => Self::append_data_line(current, "", has_data, max_event_data_bytes)?,
                "id" => {
                    current.id = Some(String::new());
                    current.id_was_explicit = true;
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[inline]
    fn reset_current_for_next_event(current: &mut SseEvent) {
        current.event = Cow::Borrowed("message");
        current.data.clear();
        current.id_was_explicit = false;
    }

    #[inline]
    fn carry_forward_event_state(current: &SseEvent) -> SseEvent {
        SseEvent {
            id: current.id.clone(),
            retry: current.retry,
            ..Default::default()
        }
    }

    #[inline]
    fn discard_after_failure(&mut self) {
        self.buffer = String::new();
        self.current = SseEvent::default();
        self.has_data = false;
        self.failed = true;
    }

    /// Process complete lines from `source`, dispatching events via `emit`.
    /// Returns the byte offset of the first unconsumed byte.
    #[inline]
    fn process_source<F>(
        source: &str,
        scan_start: usize,
        current: &mut SseEvent,
        has_data: &mut bool,
        max_event_data_bytes: usize,
        emit: &mut F,
    ) -> Result<usize, SseParseError>
    where
        F: FnMut(SseEvent),
    {
        let bytes = source.as_bytes();
        let mut start = 0usize;
        let mut search_pos = scan_start;

        // Use memchr2 to find either \r or \n
        while let Some(rel_pos) = memchr::memchr2(b'\r', b'\n', &bytes[search_pos..]) {
            let pos = search_pos + rel_pos;
            let line = &source[start..pos];
            let crlf = bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n');
            start = pos + 1 + usize::from(crlf);
            search_pos = start;

            if line.is_empty() {
                // Blank line = event boundary
                if *has_data {
                    // Trim trailing newline from data
                    if current.data.ends_with('\n') {
                        current.data.pop();
                    }
                    // Per SSE spec, an empty event name dispatches as "message".
                    if current.event.is_empty() {
                        current.event = Cow::Borrowed("message");
                    }
                    let next_event = Self::carry_forward_event_state(current);
                    emit(std::mem::take(current));
                    *current = next_event;
                    *has_data = false;
                } else {
                    Self::reset_current_for_next_event(current);
                }
            } else {
                Self::process_line(line, current, has_data, max_event_data_bytes)?;
            }
        }

        Ok(start)
    }

    /// Feed data to the parser and emit any complete events to `emit`.
    fn feed_into<F>(&mut self, data: &str, emit: F) -> Result<(), SseParseError>
    where
        F: FnMut(SseEvent),
    {
        if self.failed {
            return Ok(());
        }
        let result = self.feed_validated(data, emit);
        if result.is_err() {
            self.discard_after_failure();
        }
        result
    }

    fn feed_validated<F>(&mut self, data: &str, mut emit: F) -> Result<(), SseParseError>
    where
        F: FnMut(SseEvent),
    {
        if data.is_empty() {
            return Ok(());
        }
        let data = match self.prefix {
            ChunkPrefix::StreamStart => data.strip_prefix('\u{feff}').unwrap_or(data),
            ChunkPrefix::AfterCr => data.strip_prefix('\n').unwrap_or(data),
            ChunkPrefix::Ordinary => data,
        };
        self.prefix = if data.ends_with('\r') {
            ChunkPrefix::AfterCr
        } else {
            ChunkPrefix::Ordinary
        };
        if self.buffer.is_empty() {
            // Fast path: process data directly without copying to buffer.
            let consumed = Self::process_source(
                data,
                0,
                &mut self.current,
                &mut self.has_data,
                self.max_event_data_bytes,
                &mut emit,
            )?;
            if consumed < data.len() {
                if data.len() - consumed > MAX_BUFFER_SIZE {
                    return Err(SseParseError::BufferLimit);
                }
                self.buffer.push_str(&data[consumed..]);
            }
        } else {
            // Slow path: append fragments to the existing allocation. Rebuild
            // only after consuming a prefix, so a large completed frame does
            // not leave its allocation attached to a small unfinished tail.
            let mut combined = std::mem::take(&mut self.buffer);
            let scan_start = combined.len();
            combined.push_str(data);
            let consumed = Self::process_source(
                &combined,
                scan_start,
                &mut self.current,
                &mut self.has_data,
                self.max_event_data_bytes,
                &mut emit,
            )?;
            if consumed < combined.len() {
                if combined.len() - consumed > MAX_BUFFER_SIZE {
                    return Err(SseParseError::BufferLimit);
                }
                self.buffer = if consumed == 0 {
                    // No complete line yet: copying this growing prefix on
                    // every transport chunk makes fragmented lines quadratic.
                    combined
                } else {
                    combined[consumed..].to_string()
                };
            }
        }
        Ok(())
    }

    /// Feed data to the parser and extract any complete events.
    ///
    /// Returns a vector of parsed events. Events are delimited by blank lines.
    /// A local size-limit failure emits one `error` event after any complete
    /// prefix events. The offending event is never emitted, and subsequent
    /// `feed`/`flush` calls are empty; create a new parser for a new stream.
    pub fn feed(&mut self, data: &str) -> Vec<SseEvent> {
        let mut events = Vec::with_capacity(4);
        if let Err(error) = self.feed_into(data, |event| events.push(event)) {
            events.push(error.into_event());
        }
        events
    }

    /// Dispatch one event at a time from validated text. A borrowed chunk
    /// may contain many events carrying the same large replay ID. Consumers
    /// that stop at a matching response need never expand its suffix.
    pub(crate) fn events<'a>(&'a mut self, text: &'a str) -> impl Iterator<Item = SseEvent> + 'a {
        text.split_inclusive(['\r', '\n']).filter_map(|line| {
            // One terminator can complete at most one event. The parser
            // also recognizes a CRLF split between these slices.
            let mut event = None;
            match self.feed_into(line, |parsed| event = Some(parsed)) {
                Ok(()) => event,
                Err(error) => Some(error.into_event()),
            }
        })
    }

    /// Check if the parser has any pending data.
    pub const fn has_pending(&self) -> bool {
        !self.buffer.is_empty() || self.has_data
    }

    /// Flush any pending event (called when stream ends).
    /// A local limit failure emits one diagnostic, never a truncated event.
    pub fn flush(&mut self) -> Option<SseEvent> {
        self.try_flush()
            .unwrap_or_else(|error| Some(error.into_event()))
    }

    fn try_flush(&mut self) -> Result<Option<SseEvent>, SseParseError> {
        if self.failed {
            return Ok(None);
        }
        // First, process any remaining buffer content that doesn't end with newline
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            if let Err(error) = Self::process_line(
                &line,
                &mut self.current,
                &mut self.has_data,
                self.max_event_data_bytes,
            ) {
                self.discard_after_failure();
                return Err(error);
            }
        }

        if self.has_data {
            if self.current.data.ends_with('\n') {
                self.current.data.pop();
            }
            if self.current.event.is_empty() {
                self.current.event = Cow::Borrowed("message");
            }
            let event = std::mem::take(&mut self.current);
            self.current = SseEvent::default();
            self.has_data = false;
            Ok(Some(event))
        } else {
            Ok(None)
        }
    }
}

/// Stream wrapper for SSE events.
///
/// Converts a byte stream into an SSE event stream. Decoding stops after the
/// next event instead of eagerly expanding an entire transport chunk into
/// queued events (and cloning an inherited replay ID for each of them).
pub struct SseStream<S> {
    inner: S,
    parser: SseParser,
    pending_events: VecDeque<SseEvent>,
    pending_error: Option<std::io::Error>,
    terminated: bool,
    utf8_buffer: Vec<u8>,
    buffered_input: Vec<u8>,
    buffered_input_offset: usize,
}

impl<S> SseStream<S> {
    /// Create a new SSE stream from a byte stream.
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            parser: SseParser::new(),
            pending_events: VecDeque::new(),
            pending_error: None,
            terminated: false,
            utf8_buffer: Vec::new(),
            buffered_input: Vec::new(),
            buffered_input_offset: 0,
        }
    }
}

impl<S> SseStream<S>
where
    S: futures::Stream<Item = Result<Vec<u8>, std::io::Error>> + Unpin,
{
    #[inline]
    fn invalid_utf8_error() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Invalid UTF-8 in SSE stream",
        )
    }

    fn feed_parsed_chunk(
        parser: &mut SseParser,
        pending: &mut VecDeque<SseEvent>,
        s: &str,
    ) -> Result<(), std::io::Error> {
        parser
            .feed_into(s, |event| pending.push_back(event))
            .map_err(SseParseError::into_io_error)
    }

    fn feed_to_pending(&mut self, s: &str) -> Result<(), std::io::Error> {
        Self::feed_parsed_chunk(&mut self.parser, &mut self.pending_events, s)
    }

    fn process_chunk_without_utf8_tail(&mut self, bytes: &[u8]) -> Result<(), std::io::Error> {
        match std::str::from_utf8(bytes) {
            Ok(s) => {
                if !s.is_empty() {
                    self.feed_to_pending(s)?;
                }
                Ok(())
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    let s = std::str::from_utf8(&bytes[..valid_len])
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                    self.feed_to_pending(s)?;
                }

                if err.error_len().is_some() {
                    // Never skip corrupt bytes and parse their suffix. Doing so
                    // can turn a malformed tool argument into valid, different
                    // JSON, or publish a completion/checkpoint past the error.
                    // Only complete events from the valid prefix may drain.
                    Err(Self::invalid_utf8_error())
                } else {
                    // An incomplete code point is not corruption: it may be
                    // completed by the next transport chunk (at most 3 bytes).
                    self.utf8_buffer.extend_from_slice(&bytes[valid_len..]);
                    Ok(())
                }
            }
        }
    }

    fn process_chunk_with_utf8_tail(&mut self, bytes: &[u8]) -> Result<(), std::io::Error> {
        let mut remaining = bytes;
        // Complete only the carried code point. The tail never needs more
        // than four bytes, even when the next HTTP chunk is very large.
        loop {
            match std::str::from_utf8(&self.utf8_buffer) {
                Ok(s) => {
                    Self::feed_parsed_chunk(&mut self.parser, &mut self.pending_events, s)?;
                    self.utf8_buffer.clear();
                    return self.process_chunk_without_utf8_tail(remaining);
                }
                Err(err) if err.error_len().is_some() => return Err(Self::invalid_utf8_error()),
                Err(_) => {
                    let Some((&next, rest)) = remaining.split_first() else {
                        return Ok(());
                    };
                    self.utf8_buffer.push(next);
                    remaining = rest;
                }
            }
        }
    }

    fn process_chunk(&mut self, bytes: &[u8]) -> Result<(), std::io::Error> {
        if self.utf8_buffer.is_empty() {
            self.process_chunk_without_utf8_tail(bytes)
        } else {
            self.process_chunk_with_utf8_tail(bytes)
        }
    }

    /// Consume one line or the remaining partial line without copying the
    /// transport chunk. The parser handles CRLF and split UTF-8 as before.
    fn process_buffered_line(&mut self) -> Result<usize, std::io::Error> {
        let bytes = std::mem::take(&mut self.buffered_input);
        let start = self.buffered_input_offset;
        let mut end = memchr::memchr2(b'\r', b'\n', &bytes[start..])
            .map_or(bytes.len(), |offset| start + offset + 1);
        // Consume a contiguous CRLF in one step. With split CRLF the parser
        // consumes the LF on the next feed, without delaying dispatch.
        if bytes[end - 1] == b'\r' && bytes.get(end) == Some(&b'\n') {
            end += 1;
        }
        let result = self.process_chunk(&bytes[start..end]);
        if end < bytes.len() {
            self.buffered_input = bytes;
            self.buffered_input_offset = end;
        } else {
            self.buffered_input_offset = 0;
        }
        result.map(|()| end - start)
    }

    fn finish_with_error(
        &mut self,
        error: std::io::Error,
    ) -> Poll<Option<Result<SseEvent, std::io::Error>>> {
        // Complete events before the failure retain wire order; everything
        // else is discarded. No caller can resume this transport or flush a
        // partial frame after observing its error.
        self.parser = SseParser::new();
        self.utf8_buffer = Vec::new();
        self.buffered_input = Vec::new();
        self.buffered_input_offset = 0;
        self.terminated = true;
        if let Some(event) = self.pending_events.pop_front() {
            self.pending_error = Some(error);
            Poll::Ready(Some(Ok(event)))
        } else {
            Poll::Ready(Some(Err(error)))
        }
    }

    fn poll_stream_end(&mut self) -> Poll<Option<Result<SseEvent, std::io::Error>>> {
        if !self.utf8_buffer.is_empty() {
            return self.finish_with_error(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Stream ended with incomplete UTF-8 sequence",
            ));
        }

        match self.parser.try_flush() {
            Ok(event) => {
                self.terminated = true;
                Poll::Ready(event.map(Ok))
            }
            Err(error) => self.finish_with_error(error.into_io_error()),
        }
    }

    /// Poll for the next SSE event.
    pub fn poll_next_event(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<SseEvent, std::io::Error>>> {
        if let Some(event) = self.pending_events.pop_front() {
            return Poll::Ready(Some(Ok(event)));
        }
        if let Some(err) = self.pending_error.take() {
            return Poll::Ready(Some(Err(err)));
        }
        if self.terminated {
            return Poll::Ready(None);
        }

        // Bound both source polls and parsing within a coalesced chunk. Stop
        // as soon as an event is available, retaining only raw unread input.
        // Comments, metadata-only blocks and empty chunks must all yield so
        // the executor can poll cancellation, deadlines, and other agents.
        let mut chunks = 0;
        let mut steps = 0;
        let mut bytes_processed = 0usize;
        while steps < MAX_PARSE_STEPS_PER_POLL && bytes_processed < TARGET_BYTES_PER_POLL {
            if self.buffered_input.is_empty() {
                if chunks == MAX_CHUNKS_PER_POLL {
                    break;
                }
                match Pin::new(&mut self.inner).poll_next(cx) {
                    Poll::Ready(Some(Ok(bytes))) => {
                        chunks += 1;
                        self.buffered_input = bytes;
                        self.buffered_input_offset = 0;
                        if self.buffered_input.is_empty() {
                            continue;
                        }
                    }
                    Poll::Ready(Some(Err(error))) => return self.finish_with_error(error),
                    Poll::Ready(None) => return self.poll_stream_end(),
                    Poll::Pending => return Poll::Pending,
                }
            }

            match self.process_buffered_line() {
                Ok(consumed) => bytes_processed = bytes_processed.saturating_add(consumed),
                Err(error) => return self.finish_with_error(error),
            }
            steps += 1;
            if let Some(event) = self.pending_events.pop_front() {
                return Poll::Ready(Some(Ok(event)));
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<S> futures::Stream for SseStream<S>
where
    S: futures::Stream<Item = Result<Vec<u8>, std::io::Error>> + Unpin,
{
    type Item = Result<SseEvent, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.poll_next_event(cx)
    }
}

impl<S> futures::stream::FusedStream for SseStream<S>
where
    S: futures::Stream<Item = Result<Vec<u8>, std::io::Error>> + Unpin,
{
    fn is_terminated(&self) -> bool {
        self.terminated && self.pending_events.is_empty() && self.pending_error.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use futures::stream;
    use proptest::prelude::*;
    use serde_json::json;
    use std::fmt::Write as _;
    use std::io::ErrorKind;
    use std::pin::Pin;

    #[derive(Debug, Clone)]
    struct GeneratedEvent {
        event: Option<String>,
        id: Option<String>,
        retry: Option<u32>,
        data: Vec<String>,
        comment: Option<String>,
    }

    #[derive(Debug, Clone, Copy)]
    enum LineEnding {
        Lf,
        Cr,
        CrLf,
    }

    impl LineEnding {
        fn as_str(self) -> &'static str {
            match self {
                Self::Lf => "\n",
                Self::Cr => "\r",
                Self::CrLf => "\r\n",
            }
        }
    }

    impl GeneratedEvent {
        fn render(&self) -> String {
            let mut out = String::new();
            if let Some(comment) = &self.comment {
                out.push(':');
                out.push_str(comment);
                out.push('\n');
            }
            if let Some(event) = &self.event {
                out.push_str("event: ");
                out.push_str(event);
                out.push('\n');
            }
            if let Some(id) = &self.id {
                out.push_str("id: ");
                out.push_str(id);
                out.push('\n');
            }
            if let Some(retry) = &self.retry {
                out.push_str("retry: ");
                out.push_str(&retry.to_string());
                out.push('\n');
            }
            for line in &self.data {
                out.push_str("data: ");
                out.push_str(line);
                out.push('\n');
            }
            out.push('\n');
            out
        }
    }

    fn ascii_line() -> impl Strategy<Value = String> {
        // ASCII printable range (no CR/LF), keeps chunking safe with byte splits.
        "[ -~]{0,24}".prop_map(|s| s)
    }

    fn event_strategy() -> impl Strategy<Value = GeneratedEvent> {
        (
            prop::option::of("[a-z_]{1,12}"),
            prop::option::of("[0-9]{1,8}"),
            prop::option::of(0u32..5000),
            prop::collection::vec(ascii_line(), 1..4),
            prop::option::of(ascii_line()),
        )
            .prop_map(|(event, id, retry, data, comment)| GeneratedEvent {
                event,
                id,
                retry,
                data,
                comment,
            })
    }

    fn line_ending_strategy() -> impl Strategy<Value = LineEnding> {
        prop_oneof![
            Just(LineEnding::Lf),
            Just(LineEnding::Cr),
            Just(LineEnding::CrLf),
        ]
    }

    fn unicode_line() -> impl Strategy<Value = String> {
        prop::collection::vec(
            any::<char>().prop_filter("no CR/LF", |c| *c != '\r' && *c != '\n'),
            0..24,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    fn id_field_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => "[ -~]{0,24}".prop_map(|s| s),
            1 => ("[ -~]{0,12}", "[ -~]{0,12}").prop_map(|(head, tail)| format!("{head}\0{tail}")),
        ]
    }

    fn retry_field_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            6 => (0u64..=50_000u64).prop_map(|n| n.to_string()),
            2 => (u64::MAX - 10..=u64::MAX).prop_map(|n| n.to_string()),
            2 => "[a-zA-Z]{1,16}".prop_map(|s| s),
            1 => "-[0-9]{1,24}".prop_map(|s| s),
            1 => "\\+[0-9]{1,24}".prop_map(|s| s),
            1 => ((u128::from(u64::MAX) + 1)..=(u128::from(u64::MAX) + 50_000))
                .prop_map(|n| n.to_string()),
            1 => Just(String::new()),
        ]
    }

    fn oversized_data_len_strategy() -> impl Strategy<Value = usize> {
        // Keep average runtime reasonable while still exercising multi-megabyte inputs.
        prop_oneof![
            10 => 1024usize..=65_536usize,
            5 => 65_537usize..=262_144usize,
            2 => 262_145usize..=1_048_576usize,
            1 => 1_048_577usize..=3_145_728usize,
        ]
    }

    fn render_stream(events: &[GeneratedEvent], terminal_delimiter: bool) -> String {
        let mut out = String::new();
        for event in events {
            out.push_str(&event.render());
        }
        if !terminal_delimiter && out.ends_with('\n') {
            out.pop();
        }
        out
    }

    fn render_stream_with_line_endings(
        events: &[GeneratedEvent],
        terminal_delimiter: bool,
        line_ending: LineEnding,
    ) -> String {
        let canonical = render_stream(events, terminal_delimiter);
        if matches!(line_ending, LineEnding::Lf) {
            canonical
        } else {
            canonical.replace('\n', line_ending.as_str())
        }
    }

    fn parse_all(input: &str) -> Vec<SseEvent> {
        let mut parser = SseParser::new();
        let mut events = parser.feed(input);
        if let Some(event) = parser.flush() {
            events.push(event);
        }
        events
    }

    fn parse_chunked(input: &str, chunk_sizes: &[usize]) -> Vec<SseEvent> {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        let bytes = input.as_bytes();
        let mut start = 0usize;

        for &size in chunk_sizes {
            if start >= bytes.len() {
                break;
            }
            let end = (start + size).min(bytes.len());
            let chunk = std::str::from_utf8(&bytes[start..end]).expect("ascii chunks");
            events.extend(parser.feed(chunk));
            start = end;
        }

        if start < bytes.len() {
            let chunk = std::str::from_utf8(&bytes[start..]).expect("ascii remainder");
            events.extend(parser.feed(chunk));
        }

        if let Some(event) = parser.flush() {
            events.push(event);
        }

        events
    }

    fn split_bytes(input: &[u8], chunk_sizes: &[usize]) -> Vec<Vec<u8>> {
        let mut chunks = Vec::new();
        let mut start = 0usize;

        for &size in chunk_sizes {
            if start >= input.len() {
                break;
            }
            let end = (start + size).min(input.len());
            chunks.push(input[start..end].to_vec());
            start = end;
        }

        if start < input.len() {
            chunks.push(input[start..].to_vec());
        }

        chunks
    }

    fn parse_stream_chunks(chunks: Vec<Vec<u8>>) -> (Vec<SseEvent>, Vec<ErrorKind>) {
        let mut stream = SseStream::new(stream::iter(
            chunks.into_iter().map(Ok::<Vec<u8>, std::io::Error>),
        ));
        let mut events = Vec::new();
        let mut errors = Vec::new();

        futures::executor::block_on(async {
            while let Some(item) = stream.next().await {
                match item {
                    Ok(event) => events.push(event),
                    Err(err) => errors.push(err.kind()),
                }
            }
        });

        (events, errors)
    }

    fn parse_stream_chunks_limited(
        chunks: Vec<Vec<u8>>,
        max_items: usize,
    ) -> (Vec<SseEvent>, Vec<ErrorKind>) {
        let mut stream = SseStream::new(stream::iter(
            chunks.into_iter().map(Ok::<Vec<u8>, std::io::Error>),
        ));
        let mut events = Vec::new();
        let mut errors = Vec::new();

        futures::executor::block_on(async {
            for _ in 0..max_items {
                let Some(item) = stream.next().await else {
                    break;
                };
                match item {
                    Ok(event) => events.push(event),
                    Err(err) => errors.push(err.kind()),
                }
            }
        });

        (events, errors)
    }

    fn parse_stream_single_chunk(input: &[u8]) -> (Vec<SseEvent>, Vec<ErrorKind>) {
        parse_stream_chunks(vec![input.to_vec()])
    }

    fn parse_stream_chunked(
        input: &[u8],
        chunk_sizes: &[usize],
    ) -> (Vec<SseEvent>, Vec<ErrorKind>) {
        let chunks = split_bytes(input, chunk_sizes);
        parse_stream_chunks(chunks)
    }

    fn parse_stream_chunked_limited(
        input: &[u8],
        chunk_sizes: &[usize],
        max_items: usize,
    ) -> (Vec<SseEvent>, Vec<ErrorKind>) {
        let chunks = split_bytes(input, chunk_sizes);
        parse_stream_chunks_limited(chunks, max_items)
    }

    fn diag_json(
        fixture_id: &str,
        parser: &SseParser,
        input: &str,
        expected: &str,
        actual: &str,
    ) -> String {
        json!({
            "fixture_id": fixture_id,
            "seed": "deterministic-static",
            "env": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "cwd": std::env::current_dir().ok().map(|path| path.display().to_string()),
            },
            "input_preview": input,
            "parser_state": {
                "has_pending": parser.has_pending(),
            },
            "expected": expected,
            "actual": actual,
        })
        .to_string()
    }

    #[test]
    fn test_simple_event() {
        let mut parser = SseParser::new();
        let events = parser.feed("data: hello\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "message");
        assert_eq!(events[0].data, "hello");
    }

    #[test]
    fn test_multiline_data() {
        let mut parser = SseParser::new();
        let events = parser.feed("data: line1\ndata: line2\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn test_named_event() {
        let mut parser = SseParser::new();
        let events = parser.feed("event: ping\ndata: {}\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "ping");
        assert_eq!(events[0].data, "{}");
    }

    #[test]
    fn test_event_with_id() {
        let mut parser = SseParser::new();
        let events = parser.feed("id: 123\ndata: test\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, Some("123".to_string()));
        assert!(events[0].id_was_explicit);
        assert_eq!(events[0].data, "test");
    }

    #[test]
    fn test_last_event_id_persists_across_dispatched_events() {
        let mut parser = SseParser::new();
        let events = parser.feed("id: 123\ndata: first\n\ndata: second\n\n");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].id.as_deref(), Some("123"));
        assert_eq!(events[1].id.as_deref(), Some("123"));
        assert!(events[0].id_was_explicit);
        assert!(!events[1].id_was_explicit);
        assert_eq!(events[1].data, "second");
    }

    #[test]
    fn test_id_only_block_is_inherited_but_not_explicit_on_next_event() {
        let mut parser = SseParser::new();
        let events = parser.feed("id: 123\n\ndata: later\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id.as_deref(), Some("123"));
        assert!(!events[0].id_was_explicit);
        assert_eq!(events[0].data, "later");
    }

    #[test]
    fn test_multiple_events() {
        let mut parser = SseParser::new();
        let events = parser.feed("data: first\n\ndata: second\n\n");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "first");
        assert_eq!(events[1].data, "second");
    }

    #[test]
    fn test_incremental_feed() {
        let mut parser = SseParser::new();

        // Feed partial data
        let events = parser.feed("data: hel");
        assert!(events.is_empty());

        // Feed more
        let events = parser.feed("lo\n");
        assert!(events.is_empty());

        // Feed blank line to complete event
        let events = parser.feed("\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
    }

    #[test]
    fn test_buffer_no_duplication_on_straddle() {
        // Test that buffer content is not duplicated when data straddles event boundaries.
        // This exercises the slow-path scenario that previously had a buffer duplication bug.
        let mut parser = SseParser::new();

        // Feed partial event data that fills buffer but doesn't complete event
        let events = parser.feed("data: start");
        assert!(events.is_empty());
        assert!(parser.has_pending()); // Buffer should have partial data

        // Feed more data that triggers slow path processing and leaves partial data
        let events = parser.feed("_middle_incomplete");
        assert!(events.is_empty());
        assert!(parser.has_pending()); // Should still have buffered data

        // Complete the event - this should work without duplicated data
        let events = parser.feed("\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "start_middle_incomplete");

        // Verify buffer is clean for next event
        let events = parser.feed("data: second\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "second");
    }

    #[test]
    fn fragmented_line_reuses_existing_buffer_capacity() {
        let mut parser = SseParser::new();
        assert!(parser.feed("data: ").is_empty());
        let fragment = "payload-🦀λ".repeat(128);
        let fragments = 128;
        // Observe allocation reuse without a wall-clock threshold or relying
        // on an allocator's growth policy. The old path copies the entire
        // unfinished line even when this allocation already has enough room.
        parser.buffer.reserve(fragment.len() * fragments + 1);
        let allocation = parser.buffer.as_ptr();
        for index in 0..fragments {
            assert!(parser.feed(&fragment).is_empty());
            assert_eq!(parser.buffer.as_ptr(), allocation, "fragment {index}");
        }
        assert!(parser.feed("").is_empty());
        assert_eq!(parser.buffer.as_ptr(), allocation);
        // CR completes the line immediately and releases the consumed prefix.
        assert!(parser.feed("\r").is_empty());
        assert_eq!(parser.buffer.capacity(), 0);
        let events = parser.feed("\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, fragment.repeat(fragments));
        assert!(!parser.has_pending());
        assert_eq!(parser.buffer.capacity(), 0);
    }

    #[test]
    fn fragmented_line_completion_reclaims_capacity_and_preserves_following_frame() {
        let mut parser = SseParser::new();
        assert!(
            parser
                .feed("id: saved\nretry: 40\nevent: first\ndata: ")
                .is_empty()
        );
        let payload = "x".repeat(128 * 1024);
        assert!(parser.feed(&payload).is_empty());
        let events = parser.feed("\n\nevent: second\ndata: n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "first");
        assert_eq!(events[0].data, payload);
        assert_eq!(events[0].id.as_deref(), Some("saved"));
        assert!(events[0].id_was_explicit);
        assert_eq!(parser.buffer, "data: n");
        // Reuse must not keep a consumed large frame resident indefinitely.
        assert!(parser.buffer.capacity() < 1024);

        assert!(parser.feed("ext 🦀\r").is_empty());
        let events = parser.feed("\n\r\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "second");
        assert_eq!(events[0].data, "next 🦀");
        assert_eq!(events[0].id.as_deref(), Some("saved"));
        assert!(!events[0].id_was_explicit);
        assert_eq!(events[0].retry, Some(40));
        assert!(!parser.has_pending());
    }

    #[test]
    fn retained_fragment_buffer_limit_remains_terminal() {
        let mut parser = SseParser::new();
        let events = parser.feed("data: good\n\nid: rejected\ndata: ");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "good");
        let payload = "x".repeat(MAX_BUFFER_SIZE - "data: ".len());
        assert!(parser.feed(&payload).is_empty());
        assert_eq!(parser.buffer.len(), MAX_BUFFER_SIZE);

        let events = parser.feed("x");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "error");
        assert_eq!(events[0].data, "SSE buffer limit exceeded");
        assert!(events[0].id.is_none());
        assert_eq!(parser.buffer.capacity(), 0);
        assert!(!parser.has_pending());
        assert!(parser.feed("\n\ndata: [DONE]\n\n").is_empty());
        assert!(parser.flush().is_none());
    }

    #[test]
    fn test_comment_ignored() {
        let mut parser = SseParser::new();
        let events = parser.feed(":this is a comment\ndata: actual\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "actual");
    }

    #[test]
    fn test_retry_field() {
        let mut parser = SseParser::new();
        let events = parser.feed("retry: 3000\ndata: test\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].retry, Some(3000));
    }

    #[test]
    fn test_retry_field_rejects_non_digit_prefix() {
        let mut parser = SseParser::new();
        let events = parser.feed("retry: +3000\ndata: test\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].retry, None);
    }

    #[test]
    fn test_retry_only_control_frames_update_hint_without_events() {
        let mut parser = SseParser::new();
        assert_eq!(parser.retry_interval_ms(), None);
        assert!(parser.feed("retry: 3000\n\n").is_empty());
        assert_eq!(parser.retry_interval_ms(), Some(3000));
        assert!(parser.feed("retry: 12").is_empty());
        assert_eq!(parser.retry_interval_ms(), Some(3000));
        assert!(parser.feed("50\r\n\r\n").is_empty());
        assert_eq!(parser.retry_interval_ms(), Some(1250));
        assert!(parser.feed("retry: 6000").is_empty());
        assert!(parser.flush().is_none());
        assert_eq!(parser.retry_interval_ms(), Some(6000));
    }

    #[test]
    fn test_invalid_retry_fields_preserve_last_valid_hint() {
        let mut parser = SseParser::new();
        assert!(parser.feed("retry: 3000\n\n").is_empty());
        for invalid in ["", "+1", "-1", "1x", "18446744073709551616"] {
            assert!(parser.feed(&format!("retry: {invalid}\n\n")).is_empty());
            assert_eq!(parser.retry_interval_ms(), Some(3000));
        }
        let events = parser.feed("data: response\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].retry, Some(3000));
    }

    #[test]
    fn test_retry_hint_persists_across_dispatched_events() {
        let mut parser = SseParser::new();
        let events = parser.feed("retry: 3000\ndata: first\n\ndata: second\n\n");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].retry, Some(3000));
        assert_eq!(events[1].retry, Some(3000));
    }

    #[test]
    fn test_append_data_line_enforces_projected_limit() {
        let mut current = SseEvent::default();
        let mut has_data = false;

        SseParser::append_data_line(&mut current, "ab", &mut has_data, 3).expect("at cap");
        assert_eq!(current.data, "ab\n");
        assert!(has_data);

        assert_eq!(
            SseParser::append_data_line(&mut current, "c", &mut has_data, 3),
            Err(SseParseError::EventDataLimit)
        );
        assert_eq!(current.data, "ab\n");
    }

    #[test]
    fn test_data_cap_single_oversized_line_via_feed() {
        // The complete oversized frame is rejected, not replaced by empty data.
        let mut parser = SseParser::with_max_event_data_bytes(10);
        let events = parser.feed("data: this-is-longer-than-ten-bytes\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "error");
        assert_eq!(events[0].data, "SSE event data limit exceeded");
        assert!(!parser.has_pending());
    }

    #[test]
    fn test_data_cap_accumulation_via_feed() {
        // No accepted prefix of a failed multi-line event may escape.
        let mut parser = SseParser::with_max_event_data_bytes(10);
        // "abc\n" = 4 bytes after first append
        let events = parser.feed("data: abc\ndata: def\ndata: ghi\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "error");
        assert_eq!(events[0].data, "SSE event data limit exceeded");
    }

    #[test]
    fn test_data_cap_exact_boundary_via_feed() {
        // Data that exactly reaches the cap should be accepted.
        let mut parser = SseParser::with_max_event_data_bytes(4);
        // "abc\n" = 4 bytes, exactly at cap
        let events = parser.feed("data: abc\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "abc");
    }

    #[test]
    fn test_data_cap_stops_later_events() {
        // A later completion marker must not hide the earlier size failure.
        let mut parser = SseParser::with_max_event_data_bytes(6);
        let events = parser.feed("data: abcde\ndata: rejected\n\ndata: ok\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "error");
        assert_eq!(events[0].data, "SSE event data limit exceeded");
        assert!(parser.feed("data: later\n\n").is_empty());
        assert!(parser.flush().is_none());
    }

    #[test]
    fn test_data_cap_chunked_delivery() {
        // Cap enforcement must work even when data arrives in small chunks.
        let mut parser = SseParser::with_max_event_data_bytes(10);
        parser.feed("data: abc\n");
        parser.feed("data: def\n");
        // "abc\n" (4) + "def\n" (4) = 8; "toolong\n" (8) would make 16 > 10
        let events = parser.feed("data: toolong\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "error");
        assert_eq!(events[0].data, "SSE event data limit exceeded");
    }

    #[test]
    fn test_data_cap_flush_path() {
        // Cap must also be enforced when the stream ends without a trailing blank line.
        let mut parser = SseParser::with_max_event_data_bytes(6);
        assert!(parser.feed("data: abcde\n").is_empty());
        assert!(parser.feed("data: no").is_empty());
        // "abcde\n" = 6 bytes at cap; "no\n" (3) would make 9 > 6 → rejected.
        let event = parser.flush().expect("size failure at EOF");
        assert_eq!(event.event, "error");
        assert_eq!(event.data, "SSE event data limit exceeded");
        assert!(parser.flush().is_none());
        assert!(parser.feed("data: ok\n\n").is_empty());
    }

    #[test]
    fn test_keep_alive_comment_does_not_emit_event() {
        let mut parser = SseParser::new();
        let events = parser.feed(": keepalive\n\n");
        assert!(events.is_empty());
    }

    #[test]
    fn test_crlf_handling() {
        let mut parser = SseParser::new();
        let events = parser.feed("data: hello\r\n\r\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
    }

    #[test]
    fn split_crlf_ends_each_line_once_even_across_empty_feeds() {
        let mut parser = SseParser::new();
        assert!(parser.feed("id: checkpoint\rdata: first\r").is_empty());
        assert!(parser.feed("").is_empty());
        assert!(parser.feed("\ndata: second\r").is_empty());
        let events = parser.feed("\r");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "first\nsecond");
        assert_eq!(events[0].id.as_deref(), Some("checkpoint"));
        assert!(events[0].id_was_explicit);
        assert!(!parser.has_pending());
        assert!(parser.feed("\n").is_empty());
        assert!(parser.flush().is_none());
    }

    #[test]
    fn cr_delimited_event_is_ready_while_transport_stays_open() {
        let source = stream::iter([Ok(b"data: [DONE]\r\r".to_vec())]).chain(stream::pending());
        let mut stream = SseStream::new(source);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let Poll::Ready(Some(Ok(event))) = Pin::new(&mut stream).poll_next_event(&mut cx) else {
            panic!("a completed terminal frame must not wait for transport EOF or another byte");
        };
        assert_eq!(event.data, "[DONE]");
        assert!(Pin::new(&mut stream).poll_next_event(&mut cx).is_pending());
    }

    #[test]
    fn cr_delimited_prefix_precedes_bad_utf8() {
        let (events, errors) = parse_stream_chunks(vec![b"data: complete\r\r\xff".to_vec()]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "complete");
        assert_eq!(errors, [ErrorKind::InvalidData]);
    }

    #[test]
    fn test_flush_pending() {
        let mut parser = SseParser::new();
        let events = parser.feed("data: incomplete");
        assert!(events.is_empty());
        assert!(parser.has_pending());

        // Flush at stream end
        let event = parser.flush();
        assert!(event.is_some());
        assert_eq!(event.unwrap().data, "incomplete");
    }

    #[test]
    fn test_event_without_data_is_ignored() {
        let mut parser = SseParser::new();
        let events = parser.feed("event: ping\n\n");
        assert!(
            events.is_empty(),
            "event block without data should not emit an event"
        );
    }

    #[test]
    fn test_unknown_field_is_ignored() {
        let mut parser = SseParser::new();
        let events = parser.feed("foo: bar\ndata: hello\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
        assert_eq!(events[0].event, "message");
    }

    #[test]
    fn test_error_event_parsing() {
        let mut parser = SseParser::new();
        let events = parser.feed("event: error\ndata: {\"message\":\"boom\"}\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "error");
        assert_eq!(events[0].data, "{\"message\":\"boom\"}");
    }

    #[test]
    fn test_empty_event_field_defaults_to_message() {
        let mut parser = SseParser::new();
        let input = "event\ndata: hello\n\n";
        let events = parser.feed(input);
        let diag = diag_json(
            "sse-empty-event-field-default",
            &parser,
            input,
            r#"{"event":"message","data":"hello"}"#,
            &format!("{events:?}"),
        );

        assert_eq!(events.len(), 1, "{diag}");
        assert_eq!(events[0].event, "message", "{diag}");
        assert_eq!(events[0].data, "hello", "{diag}");
    }

    #[test]
    fn test_large_payload_event() {
        let mut parser = SseParser::new();
        let payload = "x".repeat(128 * 1024);
        let input = format!("data: {payload}\n\n");
        let events = parser.feed(&input);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data.len(), payload.len());
        assert_eq!(events[0].data, payload);
    }

    #[test]
    fn test_buffer_limit_overflow_discards_and_poisons_parser_state() {
        let mut parser = SseParser::new();
        assert!(parser.feed("data: stale\n").is_empty());

        let oversized = "x".repeat(10 * 1024 * 1024 + 1);
        let overflow_events = parser.feed(&oversized);
        assert_eq!(overflow_events.len(), 1);
        assert_eq!(overflow_events[0].event, "error");
        assert_eq!(overflow_events[0].data, "SSE buffer limit exceeded");

        assert!(!parser.has_pending());
        assert!(parser.buffer.capacity() < 1024);
        assert!(parser.flush().is_none());

        assert!(parser.feed("data: fresh\n\n").is_empty());
        let mut fresh_parser = SseParser::new();
        let fresh = fresh_parser.feed("data: fresh\n\n");
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].data, "fresh");
    }

    #[test]
    fn test_large_complete_chunk_does_not_trip_buffer_limit_fast_path() {
        let mut parser = SseParser::new();
        let payload = "x".repeat(10 * 1024 * 1024 + 1);
        let events = parser.feed(&format!("data: {payload}\n\n"));

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "message");
        assert_eq!(events[0].data.len(), payload.len());
        assert_eq!(events[0].data, payload);
        assert!(!parser.has_pending());
        assert!(parser.buffer.capacity() < 1024);
        assert!(parser.flush().is_none());
    }

    #[test]
    fn test_large_complete_chunk_does_not_trip_buffer_limit_with_buffered_prefix() {
        let mut parser = SseParser::new();
        assert!(parser.feed("data: ").is_empty());

        let payload = "x".repeat(10 * 1024 * 1024 + 1);
        let events = parser.feed(&format!("{payload}\n\n"));

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "message");
        assert_eq!(events[0].data.len(), payload.len());
        assert_eq!(events[0].data, payload);
        assert!(!parser.has_pending());
        assert!(parser.buffer.capacity() < 1024);
        assert!(parser.flush().is_none());
    }

    #[test]
    fn test_rapid_sequential_events() {
        let mut parser = SseParser::new();
        let mut input = String::new();
        for i in 0..200 {
            let _ = write!(&mut input, "event: e{i}\ndata: payload{i}\n\n");
        }
        let events = parser.feed(&input);
        assert_eq!(events.len(), 200);
        assert_eq!(events[0].event, "e0");
        assert_eq!(events[0].data, "payload0");
        assert_eq!(events[199].event, "e199");
        assert_eq!(events[199].data, "payload199");
    }

    #[test]
    fn test_stream_event_name_matrix() {
        let names = [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
            "message",
            "error",
            "ping",
            "response.created",
            "response.output_text.delta",
            "response.completed",
        ];

        let mut parser = SseParser::new();
        let mut input = String::new();
        for name in names {
            let _ = write!(&mut input, "event: {name}\ndata: {{}}\n\n");
        }

        let events = parser.feed(&input);
        assert_eq!(events.len(), names.len());
        for (idx, name) in names.iter().enumerate() {
            assert_eq!(events[idx].event, *name);
            assert_eq!(events[idx].data, "{}");
        }
    }

    #[test]
    fn test_anthropic_style_events() {
        let mut parser = SseParser::new();

        // Simulate Anthropic API response
        let events = parser.feed(
            r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_123"}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_stop
data: {"type":"message_stop"}

"#,
        );

        assert_eq!(events.len(), 5);
        assert_eq!(events[0].event, "message_start");
        assert!(events[0].data.contains("message_start"));
        assert_eq!(events[1].event, "content_block_start");
        assert_eq!(events[2].event, "content_block_delta");
        assert!(events[2].data.contains("Hello"));
        assert_eq!(events[3].event, "content_block_stop");
        assert_eq!(events[4].event, "message_stop");
    }

    #[test]
    fn test_stream_yields_multiple_events_from_one_chunk() {
        let bytes = b"data: first\n\ndata: second\n\n".to_vec();
        let mut stream = SseStream::new(stream::iter(vec![Ok(bytes)]));

        futures::executor::block_on(async {
            let first = stream.next().await.expect("first event").expect("ok");
            assert_eq!(first.data, "first");

            let second = stream.next().await.expect("second event").expect("ok");
            assert_eq!(second.data, "second");

            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn test_stream_handles_utf8_split_across_chunks() {
        // Snowman is a 3-byte UTF-8 sequence: E2 98 83. Split it across chunks.
        let chunks = vec![Ok(b"data: \xE2".to_vec()), Ok(b"\x98\x83\n\n".to_vec())];
        let mut stream = SseStream::new(stream::iter(chunks));

        futures::executor::block_on(async {
            let event = stream.next().await.expect("event").expect("ok");
            assert_eq!(event.data, "☃");
            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn test_stream_handles_crlf_split_across_partial_frames() {
        let chunks = vec![
            Ok(b"data: first\r".to_vec()),
            Ok(b"\n".to_vec()),
            Ok(b"\r".to_vec()),
            Ok(b"\n".to_vec()),
        ];
        let mut stream = SseStream::new(stream::iter(chunks));

        futures::executor::block_on(async {
            let first = stream.next().await.expect("first event").expect("ok");
            let diag = json!({
                "fixture_id": "sse-crlf-split-across-chunks",
                "seed": "deterministic-static",
                "expected": {"event": "message", "data": "first"},
                "actual": {"event": first.event, "data": first.data},
            })
            .to_string();
            assert_eq!(first.data, "first", "{diag}");
            assert!(stream.next().await.is_none(), "{diag}");
        });
    }

    #[test]
    fn test_stream_flushes_pending_event_at_end() {
        let mut stream = SseStream::new(stream::iter(vec![Ok(b"data: last".to_vec())]));

        futures::executor::block_on(async {
            let event = stream.next().await.expect("event").expect("ok");
            assert_eq!(event.data, "last");
            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn test_stream_flush_eof_is_terminal_for_repeated_polls() {
        let inner: Pin<Box<dyn futures::Stream<Item = Result<Vec<u8>, std::io::Error>> + Send>> =
            Box::pin(stream::unfold(
                Some(b"data: last".to_vec()),
                |state| async { state.map(|bytes| (Ok(bytes), None)) },
            ));
        let mut stream = SseStream::new(inner);

        futures::executor::block_on(async {
            let event = stream.next().await.expect("event").expect("ok");
            assert_eq!(event.data, "last");
            assert!(stream.next().await.is_none());
            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn test_stream_errors_on_incomplete_utf8_at_end() {
        let mut stream = SseStream::new(stream::iter(vec![Ok(b"data: \xE2".to_vec())]));

        futures::executor::block_on(async {
            let err = stream
                .next()
                .await
                .expect("expected a result")
                .expect_err("expected utf8 error");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert!(
                stream.next().await.is_none(),
                "incomplete UTF-8 at EOF should produce a terminal error"
            );
        });
    }

    #[test]
    fn test_stream_surfaces_pending_event_before_utf8_error() {
        // Input: "data: ok\n\ndata: \xFF\n\n"
        // The valid prefix yields "ok". The corrupt event must not be repaired
        // into an empty event by deleting 0xFF and processing the suffix.
        let chunks = vec![Ok(b"data: ok\n\ndata: \xFF\n\n".to_vec())];
        let mut stream = SseStream::new(stream::iter(chunks));

        futures::executor::block_on(async {
            let first = stream.next().await.expect("first item").expect("first ok");
            let diag = json!({
                "fixture_id": "sse-valid-event-before-invalid-utf8",
                "seed": "deterministic-static",
                "expected_sequence": ["Ok(data=ok)", "Err(invalid utf8)", "None"],
                "actual_first": {"event": first.event, "data": first.data},
            })
            .to_string();
            assert_eq!(first.data, "ok", "{diag}");

            let err = stream
                .next()
                .await
                .expect("second item")
                .expect_err("second should be utf8 error");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{diag}");
            assert!(stream.next().await.is_none(), "{diag}");
            assert!(stream.next().await.is_none(), "{diag}");
        });
    }

    #[test]
    fn test_stream_rejects_remainder_after_utf8_error() {
        // "data: ok\n\n" (valid) + 0xFF (invalid) + "data: after\n\n" (valid)
        // Sent in one chunk.
        // A valid-looking event after corruption is not a recoverable suffix.
        // Expect: Ok(ok), Err(invalid), None, independent of chunk boundaries.

        let mut bytes = b"data: ok\n\n".to_vec();
        bytes.push(0xFF);
        bytes.extend_from_slice(b"data: after\n\n");

        let mut stream = SseStream::new(stream::iter(vec![Ok(bytes)]));

        futures::executor::block_on(async {
            // 1. "ok" — from valid prefix before 0xFF
            let first = stream.next().await.expect("1").expect("ok");
            assert_eq!(first.data, "ok");

            let err = stream.next().await.expect("2").expect_err("error");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn test_stream_does_not_flush_partial_tail_after_utf8_error() {
        let mut bytes = b"data: ok\n\n".to_vec();
        bytes.push(0xFF);
        bytes.extend_from_slice(b"data: partial");

        let mut stream = SseStream::new(stream::iter(vec![Ok(bytes)]));

        futures::executor::block_on(async {
            let first = stream.next().await.expect("1").expect("ok");
            assert_eq!(first.data, "ok");

            let err = stream.next().await.expect("2").expect_err("error");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert!(
                stream.next().await.is_none(),
                "utf-8 parse errors should terminate the stream without flushing a partial tail"
            );
        });
    }

    #[test]
    fn test_corrupt_tool_json_and_checkpoints_are_rejected_at_every_byte_split() {
        let invalid_sequences: &[&[u8]] = &[
            b"\xFF",
            b"\x80",
            b"\xC0\xAF",
            b"\xE2(",
            b"\xF0\x9F(",
            b"\xED\xA0\x80",
            b"\xF4\x90\x80\x80",
        ];
        for invalid in invalid_sequences {
            // Splits inside the snowman exercise the buffered UTF-8 path too.
            let mut bytes = "id: good\ndata: ☃\n\n".as_bytes().to_vec();
            bytes.extend_from_slice(b"id: bad\ndata: {\"path\":\"before");
            bytes.extend_from_slice(invalid);
            bytes.extend_from_slice(b"after\"}\n\ndata: [DONE]\n\n");
            for split in 0..=bytes.len() {
                let (events, errors) =
                    parse_stream_chunks(vec![bytes[..split].to_vec(), bytes[split..].to_vec()]);
                assert_eq!(events.len(), 1, "invalid={invalid:?}, split={split}");
                assert_eq!(events[0].data, "☃", "split={split}");
                assert_eq!(events[0].id.as_deref(), Some("good"), "split={split}");
                assert!(events[0].id_was_explicit, "split={split}");
                assert_eq!(errors, vec![ErrorKind::InvalidData], "split={split}");
            }
        }
    }

    #[test]
    fn test_corruption_drains_only_complete_prefix_without_polling_source_again() {
        let mut polls = 0;
        let inner = stream::poll_fn(move |_| {
            assert_eq!(polls, 0, "must not read beyond a corrupt transport chunk");
            polls += 1;
            Poll::Ready(Some(Ok::<_, std::io::Error>(
                b"data: one\n\ndata: two\n\ndata: partial\xFF\n\ndata: after\n\n".to_vec(),
            )))
        });
        let mut stream = SseStream::new(inner);
        futures::executor::block_on(async {
            for expected in ["one", "two"] {
                assert_eq!(stream.next().await.unwrap().unwrap().data, expected);
            }
            let error = stream.next().await.unwrap().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(stream.next().await.is_none());
            assert!(stream.next().await.is_none());
            assert!(!stream.parser.has_pending());
            assert!(stream.utf8_buffer.is_empty());
        });
    }

    #[test]
    fn test_bom_stripping_with_preceding_empty_chunk() {
        let mut parser = SseParser::new();
        // Feed empty chunk first - should not mark BOM as checked
        let events = parser.feed("");
        assert!(events.is_empty());

        // Feed content with BOM
        let events = parser.feed("\u{FEFF}data: hello\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
        // Ensure the BOM didn't end up in the field name (causing it to be ignored)
        assert_eq!(events[0].event, "message");
    }

    /// Regression test for fuzz crash artifact
    /// (crash-28de6b0685a7989f4c24ea8feea29aaa57d50053).
    ///
    /// Verifies the chunking invariant: feeding data whole, char-by-char, and
    /// split at midpoint must produce identical events and flush results.
    #[test]
    fn test_fuzz_regression_crash_28de6b() {
        let data: &[u8] = &[
            0x64, 0x3d, 0x74, 0x61, 0x3a, 0x20, 0x6c, 0x69, 0x6e, 0x65, 0x31, 0x0a, 0x5a, 0x61,
            0x74, 0x61, 0x3a, 0x20, 0x6c, 0x69, 0x6e, 0x65, 0x32, 0x0a, 0x64, 0x61, 0x74, 0x61,
            0x3a, 0x20, 0x6c, 0x9f, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd,
            0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0x28, 0xcd, 0xcd, 0xa1,
            0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xa1,
            0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xa1, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd,
            0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82,
            0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x40, 0x82, 0xcd,
            0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0xcd, 0x91,
            0x9a, 0x93, 0x69, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00,
        ];
        let input = String::from_utf8_lossy(data);

        // Whole feed
        let mut parser_whole = SseParser::new();
        let events_whole = parser_whole.feed(&input);
        let flush_whole = parser_whole.flush();

        // Char-by-char
        let mut parser_char = SseParser::new();
        let mut events_char = Vec::new();
        for ch in input.chars() {
            let mut buf = [0u8; 4];
            events_char.extend(parser_char.feed(ch.encode_utf8(&mut buf)));
        }
        let flush_char = parser_char.flush();

        // Split at midpoint
        let mid = input.len() / 2;
        let mut split_at = mid;
        while !input.is_char_boundary(split_at) && split_at < input.len() {
            split_at += 1;
        }
        let (part1, part2) = input.split_at(split_at);
        let mut parser_split = SseParser::new();
        let mut events_split: Vec<_> = parser_split.feed(part1);
        events_split.extend(parser_split.feed(part2));
        let flush_split = parser_split.flush();

        assert_eq!(events_whole, events_split, "whole vs split events");
        assert_eq!(flush_whole, flush_split, "whole vs split flush");
        assert_eq!(events_whole, events_char, "whole vs char events");
        assert_eq!(flush_whole, flush_char, "whole vs char flush");
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            max_shrink_iters: 200,
            .. ProptestConfig::default()
        })]

        #[test]
        fn sse_chunking_invariant(
            events in prop::collection::vec(event_strategy(), 1..10),
            chunk_sizes in prop::collection::vec(1usize..32, 0..20),
            terminal_delimiter in any::<bool>(),
        ) {
            let input = render_stream(&events, terminal_delimiter);
            let expected = parse_all(&input);
            let actual = parse_chunked(&input, &chunk_sizes);
            prop_assert_eq!(actual, expected);
        }

        #[test]
        fn sse_line_ending_chunking_invariant(
            events in prop::collection::vec(event_strategy(), 1..10),
            chunk_sizes in prop::collection::vec(1usize..32, 0..20),
            terminal_delimiter in any::<bool>(),
            line_ending in line_ending_strategy(),
        ) {
            let input = render_stream_with_line_endings(&events, terminal_delimiter, line_ending);
            let expected = parse_all(&input);
            let actual = parse_chunked(&input, &chunk_sizes);
            prop_assert_eq!(actual, expected);
        }

        #[test]
        fn sse_id_with_null_bytes_is_rejected(
            id in id_field_strategy(),
            data in ascii_line(),
        ) {
            let input = format!("id: {id}\ndata: {data}\n\n");
            let events = parse_all(&input);

            prop_assert_eq!(events.len(), 1);
            let expected_id = if id.contains('\0') { None } else { Some(id) };
            prop_assert_eq!(events[0].id.as_ref(), expected_id.as_ref());
        }

        #[test]
        fn sse_retry_field_fuzz_last_valid_assignment_wins(
            retry_values in prop::collection::vec(retry_field_strategy(), 1..6),
            data in ascii_line(),
        ) {
            let mut input = String::new();
            for value in &retry_values {
                let _ = writeln!(&mut input, "retry: {value}");
            }
            let _ = writeln!(&mut input, "data: {data}");
            input.push('\n');

            let events = parse_all(&input);
            prop_assert_eq!(events.len(), 1);

            let expected_retry = retry_values.iter().rev().find_map(|value| {
                if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
                    value.parse::<u64>().ok()
                } else {
                    None
                }
            });
            prop_assert_eq!(events[0].retry, expected_retry);
        }

        #[test]
        fn sse_duplicate_fields_apply_spec_semantics(
            event_names in prop::collection::vec("[a-z_]{1,12}", 1..6),
            ids in prop::collection::vec(id_field_strategy(), 0..6),
            data_lines in prop::collection::vec(ascii_line(), 1..6),
        ) {
            let mut input = String::new();

            for event_name in &event_names {
                let _ = writeln!(&mut input, "event: {event_name}");
            }
            for id in &ids {
                let _ = writeln!(&mut input, "id: {id}");
            }
            for line in &data_lines {
                let _ = writeln!(&mut input, "data: {line}");
            }
            input.push('\n');

            let events = parse_all(&input);
            prop_assert_eq!(events.len(), 1);
            prop_assert_eq!(events[0].event.as_ref(), event_names.last().expect("non-empty"));

            let expected_id = ids.iter().rfind(|id| !id.contains('\0')).cloned();
            prop_assert_eq!(events[0].id.as_ref(), expected_id.as_ref());

            let expected_data = data_lines.join("\n");
            prop_assert_eq!(events[0].data.as_str(), expected_data);
        }

        #[test]
        fn sse_oversized_data_fields_round_trip(len in oversized_data_len_strategy(),) {
            let payload = "x".repeat(len);
            let input = format!("data: {payload}\n\n");
            let events = parse_all(&input);

            prop_assert_eq!(events.len(), 1);
            prop_assert_eq!(events[0].data.len(), len);
            prop_assert_eq!(events[0].data.as_str(), payload);
        }

        #[test]
        fn sse_stream_utf8_valid_input_chunking_invariant(
            lines in prop::collection::vec(unicode_line(), 1..5),
            chunk_sizes in prop::collection::vec(1usize..16, 0..24),
        ) {
            let mut input = String::new();
            for line in &lines {
                let _ = writeln!(&mut input, "data: {line}");
            }
            input.push('\n');

            let (single_events, single_errors) = parse_stream_single_chunk(input.as_bytes());
            let (chunked_events, chunked_errors) =
                parse_stream_chunked(input.as_bytes(), &chunk_sizes);

            prop_assert!(single_errors.is_empty(), "single-chunk had UTF-8 errors");
            prop_assert!(chunked_errors.is_empty(), "chunked parse had UTF-8 errors");
            prop_assert_eq!(chunked_events, single_events);
        }

        #[test]
        fn sse_stream_bom_start_stripped_embedded_preserved(
            left in unicode_line(),
            right in unicode_line(),
            chunk_sizes in prop::collection::vec(1usize..8, 0..24),
        ) {
            let start_bom = format!("\u{FEFF}data: {left}{right}\n\n");
            let (start_events, start_errors) =
                parse_stream_chunked(start_bom.as_bytes(), &chunk_sizes);
            prop_assert!(start_errors.is_empty(), "start BOM should be valid UTF-8");
            prop_assert_eq!(start_events.len(), 1);
            let expected_start = format!("{left}{right}");
            prop_assert_eq!(start_events[0].data.as_str(), expected_start);

            let embedded_bom = format!("data: {left}\u{FEFF}{right}\n\n");
            let (embedded_events, embedded_errors) =
                parse_stream_chunked(embedded_bom.as_bytes(), &chunk_sizes);
            prop_assert!(embedded_errors.is_empty(), "embedded BOM should be preserved");
            prop_assert_eq!(embedded_events.len(), 1);
            let expected_embedded = format!("{left}\u{FEFF}{right}");
            prop_assert_eq!(embedded_events[0].data.as_str(), expected_embedded);
        }

        #[test]
        fn sse_stream_invalid_utf8_yields_invalid_data_errors(
            prefix in ascii_line(),
            suffix in ascii_line(),
            invalid_len in 1usize..4,
            chunk_sizes in prop::collection::vec(1usize..8, 0..20),
        ) {
            let mut bytes = format!("data: {prefix}\n\n").into_bytes();
            bytes.extend(std::iter::repeat_n(0xFFu8, invalid_len));
            bytes.extend(format!("data: {suffix}\n\n").as_bytes());

            let (events, errors) = parse_stream_chunked_limited(&bytes, &chunk_sizes, 32);
            prop_assert_eq!(events.len(), 1, "only the valid prefix may be emitted");
            prop_assert_eq!(events[0].data.as_str(), prefix.as_str());
            prop_assert_eq!(errors, vec![ErrorKind::InvalidData]);
            let (whole_events, whole_errors) = parse_stream_single_chunk(&bytes);
            prop_assert_eq!(events, whole_events);
            prop_assert_eq!(whole_errors, vec![ErrorKind::InvalidData]);
        }
    }

    #[test]
    fn oversized_frames_never_publish_completion_or_checkpoint_at_any_split() {
        let bytes = concat!(
            "id: good\ndata: first\n\ndata: second\n\n",
            "event: response.completed\nid: bad\ndata: {}\n",
            "data: this line exceeds the configured thirty-two byte budget\n\n",
            "id: later\ndata: [DONE]\n\n"
        )
        .as_bytes();
        for split in 0..=bytes.len() {
            let chunks = vec![Ok(bytes[..split].to_vec()), Ok(bytes[split..].to_vec())];
            let mut stream = SseStream::new(stream::iter(chunks));
            stream.parser = SseParser::with_max_event_data_bytes(32);
            futures::executor::block_on(async {
                for expected in ["first", "second"] {
                    let event = stream.next().await.expect("prefix").expect("valid");
                    assert_eq!(event.data, expected, "split={split}");
                    assert_eq!(event.id.as_deref(), Some("good"));
                }
                let error = stream
                    .next()
                    .await
                    .expect("failure")
                    .expect_err("oversized");
                assert_eq!(error.kind(), ErrorKind::InvalidData, "split={split}");
                assert_eq!(error.to_string(), "SSE event data limit exceeded");
                assert!(stream.next().await.is_none());
                assert!(stream.next().await.is_none());
            });
        }
    }

    #[test]
    fn data_limit_at_eof_is_a_terminal_stream_error() {
        let mut stream =
            SseStream::new(stream::iter(vec![
                Ok(b"data: good\n\ndata: xxxxx".to_vec()),
            ]));
        stream.parser = SseParser::with_max_event_data_bytes(5);
        futures::executor::block_on(async {
            assert_eq!(
                stream.next().await.expect("prefix").expect("ok").data,
                "good"
            );
            let error = stream
                .next()
                .await
                .expect("failure")
                .expect_err("EOF limit");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "SSE event data limit exceeded");
            assert!(stream.next().await.is_none());
            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn real_server_error_events_are_not_confused_with_local_limit_failures() {
        let bytes = concat!(
            "event: error\ndata: SSE event data limit exceeded\n\n",
            "event: error\ndata: SSE buffer limit exceeded\n\n",
            "data: ordinary\n\n"
        );
        let (events, errors) = parse_stream_single_chunk(bytes.as_bytes());
        assert!(errors.is_empty());
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].event, "error");
        assert_eq!(events[0].data, "SSE event data limit exceeded");
        assert_eq!(events[1].event, "error");
        assert_eq!(events[2].data, "ordinary");
    }

    #[test]
    fn buffered_line_limit_is_a_terminal_stream_error() {
        let mut bytes = b"data: good\n\nid: bad\ndata: ".to_vec();
        bytes.extend(std::iter::repeat_n(b'x', 10 * 1024 * 1024 + 1));
        let mut stream = SseStream::new(stream::iter(vec![
            Ok(bytes),
            Ok(b"\n\ndata: [DONE]\n\n".to_vec()),
        ]));
        futures::executor::block_on(async {
            assert_eq!(
                stream.next().await.expect("prefix").expect("ok").data,
                "good"
            );
            let error = stream
                .next()
                .await
                .expect("failure")
                .expect_err("line limit");
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "SSE buffer limit exceeded");
            assert!(stream.next().await.is_none());
            assert!(stream.next().await.is_none());
        });
        assert!(!stream.parser.has_pending());
        assert_eq!(stream.parser.buffer.capacity(), 0);
    }

    #[test]
    fn failed_direct_parser_releases_payload_and_never_exposes_its_checkpoint() {
        let mut parser = SseParser::with_max_event_data_bytes(64 * 1024);
        let payload = "x".repeat(64 * 1024 - 1);
        assert!(
            parser
                .feed(&format!("id: bad\ndata: {payload}\n"))
                .is_empty()
        );
        assert!(parser.current.data.capacity() >= payload.len());
        let events = parser.feed("data: overflow\n\ndata: [DONE]\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "error");
        assert_eq!(events[0].data, "SSE event data limit exceeded");
        assert!(events[0].id.is_none());
        assert!(!events[0].id_was_explicit);
        assert_eq!(parser.current.data.capacity(), 0);
        assert!(parser.current.id.is_none());
        assert!(parser.failed);
        assert!(!parser.has_pending());
        assert!(parser.feed("data: later\n\n").is_empty());
        assert!(parser.flush().is_none());
    }

    #[test]
    fn event_budget_resets_after_valid_events_and_counts_utf8_bytes() {
        let mut parser = SseParser::with_max_event_data_bytes(5);
        let events = parser.feed("data: 😀\n\ndata: 😀\n\n");
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| event.data == "😀"));
        // Four UTF-8 bytes + one ASCII byte + one newline exceeds five.
        let events = parser.feed("data: 😀x\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "error");
        assert_eq!(events[0].data, "SSE event data limit exceeded");
    }

    #[test]
    fn zero_data_budget_rejects_even_empty_data_without_exposing_metadata() {
        let mut parser = SseParser::with_max_event_data_bytes(0);
        assert!(parser.feed(": ping\nevent: ping\n\n").is_empty());
        let events = parser.feed("event: response.completed\nid: bad\ndata\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "error");
        assert_eq!(events[0].data, "SSE event data limit exceeded");
        assert!(events[0].id.is_none());
        assert!(parser.flush().is_none());
    }

    #[test]
    fn corrupted_tool_payloads_never_become_valid_json_at_any_chunk_boundary() {
        let prefix = b"data: first\n\ndata: second\n\n";
        let payload = b"data: {\"tool\":\"write\",\"path\":\"safe-file\"}";
        for invalid_at in 0..=payload.len() {
            let mut bytes = prefix.to_vec();
            bytes.extend_from_slice(&payload[..invalid_at]);
            bytes.push(0xff);
            bytes.extend_from_slice(&payload[invalid_at..]);
            bytes.extend_from_slice(b"\n\ndata: after\n\n");
            for split in 0..=bytes.len() {
                let (events, errors) =
                    parse_stream_chunks(vec![bytes[..split].to_vec(), bytes[split..].to_vec()]);
                let data: Vec<_> = events.iter().map(|event| event.data.as_str()).collect();
                assert_eq!(
                    data,
                    ["first", "second"],
                    "invalid={invalid_at}, split={split}"
                );
                assert_eq!(errors, [ErrorKind::InvalidData]);
            }
        }
    }

    #[test]
    fn malformed_utf8_continuations_are_terminal_across_all_splits() {
        for invalid in [
            vec![0xe2, b'x'],
            vec![0xe2, 0x98, b'x'],
            vec![0xc0, 0xaf],
            vec![0xed, 0xa0, 0x80],
            vec![0xf4, 0x90, 0x80, 0x80],
        ] {
            let mut bytes = b"data: before\n\ndata: ".to_vec();
            bytes.extend(invalid);
            bytes.extend_from_slice(b"\n\ndata: after\n\n");
            for split in 0..=bytes.len() {
                let (events, errors) =
                    parse_stream_chunks(vec![bytes[..split].to_vec(), bytes[split..].to_vec()]);
                assert_eq!(events.len(), 1, "split={split}");
                assert_eq!(events[0].data, "before");
                assert_eq!(errors, [ErrorKind::InvalidData]);
            }
        }
    }

    #[test]
    fn utf8_tail_completion_does_not_copy_the_entire_next_chunk() {
        let mut stream = SseStream::new(stream::empty());
        stream.process_chunk(b"data: \xf0").expect("partial UTF-8");
        let mut rest = b"\x9f\x98\x80".to_vec();
        rest.extend(std::iter::repeat_n(b'x', 256 * 1024));
        rest.extend_from_slice(b"\n\n");
        stream.process_chunk(&rest).expect("complete UTF-8");
        assert!(stream.utf8_buffer.is_empty());
        assert!(stream.utf8_buffer.capacity() <= 8);
        let event = stream.pending_events.pop_front().expect("event");
        assert!(event.data.starts_with('😀'));
        assert_eq!(event.data.len(), 4 + 256 * 1024);
    }

    #[test]
    fn fragmented_utf8_stream_reuses_the_unfinished_line() {
        let mut stream = SseStream::new(stream::empty());
        stream.process_chunk(b"data: ").expect("prefix");
        let payload = "🦀λ".repeat(128);
        stream.parser.buffer.reserve(payload.len());
        let allocation = stream.parser.buffer.as_ptr();
        // Every multibyte character straddles transport boundaries. Completing
        // its UTF-8 tail must not copy the preceding line again.
        for byte in payload.bytes() {
            stream.process_chunk(&[byte]).expect("UTF-8 fragment");
            assert!(stream.pending_events.is_empty());
            assert_eq!(stream.parser.buffer.as_ptr(), allocation);
        }
        stream.process_chunk(b"\n\n").expect("event boundary");
        let event = stream.pending_events.pop_front().expect("event");
        assert_eq!(event.data, payload);
        assert!(stream.pending_events.is_empty());
        assert!(stream.utf8_buffer.is_empty());
        assert!(!stream.parser.has_pending());
        assert_eq!(stream.parser.buffer.capacity(), 0);
    }

    #[test]
    fn transport_error_never_flushes_or_resumes_a_partial_event() {
        for partial in [
            b"data: partial".as_slice(),
            b"data: partial\n",
            b"data: \xe2",
        ] {
            let chunks = vec![
                Ok(b"data: before\n\n".to_vec()),
                Ok(partial.to_vec()),
                Err(std::io::Error::new(ErrorKind::ConnectionReset, "reset")),
                Ok(b"data: after\n\n".to_vec()),
            ];
            let mut stream = SseStream::new(stream::iter(chunks));
            futures::executor::block_on(async {
                assert_eq!(
                    stream.next().await.expect("before").expect("ok").data,
                    "before"
                );
                let error = stream.next().await.expect("failure").expect_err("reset");
                assert_eq!(error.kind(), ErrorKind::ConnectionReset);
                assert_eq!(error.to_string(), "reset");
                assert!(stream.next().await.is_none());
                assert!(stream.next().await.is_none());
            });
            assert!(!stream.parser.has_pending());
            assert!(stream.utf8_buffer.is_empty());
        }
    }

    #[test]
    fn fused_state_accounts_for_prefix_events_and_deferred_error() {
        use futures::stream::FusedStream;

        let mut stream = SseStream::new(stream::iter(vec![Ok(
            b"data: first\n\ndata: second\n\n\xffdata: forbidden\n\n".to_vec(),
        )]));
        futures::executor::block_on(async {
            assert!(!stream.is_terminated());
            assert_eq!(
                stream.next().await.expect("first").expect("ok").data,
                "first"
            );
            assert!(!stream.is_terminated());
            assert_eq!(
                stream.next().await.expect("second").expect("ok").data,
                "second"
            );
            assert!(!stream.is_terminated());
            assert!(stream.next().await.expect("error").is_err());
            assert!(stream.is_terminated());
            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn ready_keepalives_yield_and_wake_without_losing_the_next_event() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Wake, Waker};

        #[derive(Default)]
        struct WakeCount(AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        for keepalive in [b"".as_slice(), b": keepalive\n\n"] {
            let chunks = std::iter::repeat_with(|| Ok(keepalive.to_vec()))
                .take(128)
                .chain(std::iter::once(Ok(b"data: complete\n\n".to_vec())));
            let mut stream = SseStream::new(stream::iter(chunks));
            let count = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&count));
            let mut cx = Context::from_waker(&waker);
            assert!(Pin::new(&mut stream).poll_next_event(&mut cx).is_pending());
            assert_eq!(count.0.load(Ordering::SeqCst), 1);
            assert!(Pin::new(&mut stream).poll_next_event(&mut cx).is_pending());
            assert_eq!(count.0.load(Ordering::SeqCst), 2);
            let Poll::Ready(Some(Ok(event))) = Pin::new(&mut stream).poll_next_event(&mut cx)
            else {
                panic!("event must survive cooperative yields");
            };
            assert_eq!(event.data, "complete");
            assert!(matches!(
                Pin::new(&mut stream).poll_next_event(&mut cx),
                Poll::Ready(None)
            ));
        }
    }

    #[test]
    fn complete_metadata_limits_are_terminal_in_both_parser_paths() {
        for field in ["id: ", "event: "] {
            let payload = "x".repeat(MAX_BUFFER_SIZE + 1 - field.len());
            let input = format!(
                "id: safe\ndata: before\n\n{field}{payload}\ndata: bad\n\ndata: [DONE]\n\n"
            );
            for split in [0, 26, 32, input.len() - 1] {
                let mut parser = SseParser::new();
                let mut events = parser.feed(&input[..split]);
                events.extend(parser.feed(&input[split..]));
                assert_eq!(events.len(), 2, "field={field}, split={split}");
                assert_eq!(events[0].data, "before");
                assert_eq!(events[0].id.as_deref(), Some("safe"));
                assert_eq!(events[1].event, "error");
                assert_eq!(events[1].data, "SSE buffer limit exceeded");
                assert!(events[1].id.is_none());
                assert!(parser.failed);
                assert!(!parser.has_pending());
                assert_eq!(parser.buffer.capacity(), 0);
                assert!(parser.current.id.is_none());
                assert!(parser.feed("data: forbidden\n\n").is_empty());
                assert!(parser.flush().is_none());
            }
        }
    }

    #[test]
    fn metadata_at_the_byte_limit_is_accepted() {
        for field in ["id: ", "event: "] {
            let payload = "x".repeat(MAX_BUFFER_SIZE - field.len());
            let mut parser = SseParser::new();
            let events = parser.feed(&format!("{field}{payload}\ndata: ok\n\n"));
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, "ok");
            if field == "id: " {
                assert_eq!(events[0].id.as_deref(), Some(payload.as_str()));
                assert!(events[0].id_was_explicit);
            } else {
                assert_eq!(events[0].event.as_ref(), payload);
            }
            assert!(!parser.failed);
        }
    }

    #[test]
    fn oversized_stream_metadata_discards_unread_completion_and_releases_input() {
        use futures::stream::FusedStream;

        for field in ["id: ", "event: "] {
            let payload = "x".repeat(MAX_BUFFER_SIZE + 1);
            let input = format!("data: before\n\n{field}{payload}\ndata: bad\n\ndata: [DONE]\n\n");
            let mut stream = SseStream::new(stream::iter(vec![Ok(input.into_bytes())]));
            futures::executor::block_on(async {
                assert_eq!(stream.next().await.unwrap().unwrap().data, "before");
                let error = stream.next().await.unwrap().unwrap_err();
                assert_eq!(error.kind(), ErrorKind::InvalidData);
                assert_eq!(error.to_string(), "SSE buffer limit exceeded");
                assert!(stream.is_terminated());
                assert_eq!(stream.buffered_input.capacity(), 0);
                assert_eq!(stream.buffered_input_offset, 0);
                assert!(stream.next().await.is_none());
                assert!(stream.next().await.is_none());
            });
        }
    }

    #[test]
    fn coalesced_events_are_decoded_on_demand_without_replay_id_amplification() {
        let id = "checkpoint".repeat(1024);
        let mut input = format!("id: {id}\n");
        for index in 0..512 {
            let _ = writeln!(&mut input, "data: {index}\n");
        }
        let mut polls = 0;
        let mut input = Some(input.into_bytes());
        let inner = stream::poll_fn(move |_| {
            polls += 1;
            assert!(polls <= 2, "the source must stay fused after EOF");
            Poll::Ready(input.take().map(Ok::<_, std::io::Error>))
        });
        let mut stream = SseStream::new(inner);
        futures::executor::block_on(async {
            for index in 0..512 {
                let event = stream.next().await.unwrap().unwrap();
                assert_eq!(event.data, index.to_string());
                assert_eq!(event.id.as_deref(), Some(id.as_str()));
                assert_eq!(event.id_was_explicit, index == 0);
                assert!(stream.pending_events.is_empty(), "no eagerly cloned IDs");
                if index < 511 {
                    assert!(!stream.buffered_input.is_empty());
                }
            }
            assert_eq!(stream.buffered_input.capacity(), 0);
            assert!(stream.next().await.is_none());
            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn coalesced_non_data_lines_yield_and_self_wake() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Wake, Waker};

        #[derive(Default)]
        struct WakeCount(AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        for line in [": keepalive\n", "id: checkpoint\n", "event: ping\n"] {
            let input = format!(
                "{}data: complete\n\n",
                line.repeat(MAX_PARSE_STEPS_PER_POLL * 2)
            );
            let mut stream = SseStream::new(stream::iter(vec![Ok(input.into_bytes())]));
            let count = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&count));
            let mut cx = Context::from_waker(&waker);
            for expected_wakes in 1..=2 {
                assert!(Pin::new(&mut stream).poll_next_event(&mut cx).is_pending());
                assert_eq!(count.0.load(Ordering::SeqCst), expected_wakes);
                assert!(stream.pending_events.is_empty());
                assert!(!stream.buffered_input.is_empty());
            }
            let Poll::Ready(Some(Ok(event))) = Pin::new(&mut stream).poll_next_event(&mut cx)
            else {
                panic!("the event must remain available after cooperative yields");
            };
            assert_eq!(event.data, "complete");
            assert_eq!(stream.buffered_input.capacity(), 0);
        }
    }

    #[test]
    fn byte_budget_yields_between_large_comment_lines() {
        let line = format!(": {}\n", "x".repeat(4096));
        let input = format!("{}data: complete\n\n", line.repeat(32));
        let mut stream = SseStream::new(stream::iter(vec![Ok(input.into_bytes())]));
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut stream).poll_next_event(&mut cx).is_pending());
        assert!(stream.buffered_input_offset >= TARGET_BYTES_PER_POLL);
        assert!(stream.buffered_input_offset < TARGET_BYTES_PER_POLL + line.len());
        futures::executor::block_on(async {
            assert_eq!(stream.next().await.unwrap().unwrap().data, "complete");
            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn demand_driven_decoding_preserves_cr_and_utf8_at_every_transport_split() {
        for ending in ["\n", "\r", "\r\n"] {
            let input = format!(
                "\u{feff}id: one{ending}data: ☃{ending}{ending}\
                 id: two{ending}data: 😀{ending}{ending}"
            );
            let expected = parse_all(&input);
            let bytes = input.as_bytes();
            for split in 0..=bytes.len() {
                let (events, errors) =
                    parse_stream_chunks(vec![bytes[..split].to_vec(), bytes[split..].to_vec()]);
                assert!(errors.is_empty(), "ending={ending:?}, split={split}");
                assert_eq!(events, expected, "ending={ending:?}, split={split}");
            }
        }
    }

    #[test]
    fn demand_driven_decoding_keeps_complete_large_lines_complete() {
        let payload = "x".repeat(MAX_BUFFER_SIZE + 1);
        for ending in ["\n", "\r", "\r\n"] {
            // Internal scheduling must not turn a complete large line into
            // an oversized partial line or lose the non-ASCII field after it.
            let input = format!(
                "data: {payload}{ending}😀: ignored{ending}{ending}data: last{ending}{ending}"
            );
            let mut stream = SseStream::new(stream::iter(vec![Ok(input.into_bytes())]));
            futures::executor::block_on(async {
                assert_eq!(stream.next().await.unwrap().unwrap().data, payload);
                assert_eq!(stream.next().await.unwrap().unwrap().data, "last");
                assert!(stream.next().await.is_none());
            });
        }
    }
}
