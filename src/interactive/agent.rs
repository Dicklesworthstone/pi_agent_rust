use super::conversation::{add_usage, content_blocks_to_text, last_assistant_message};
use super::ext_session::{format_extension_ui_prompt, parse_extension_ui_response};
use super::*;

pub fn extension_commands_for_catalog(
    manager: &ExtensionManager,
) -> Vec<crate::autocomplete::NamedEntry> {
    manager
        .list_commands()
        .into_iter()
        .filter_map(|cmd| {
            let name = cmd.get("name")?.as_str()?.to_string();
            let description = cmd
                .get("description")
                .and_then(|d| d.as_str())
                .map(std::string::ToString::to_string);
            Some(crate::autocomplete::NamedEntry { name, description })
        })
        .collect()
}

pub(super) fn build_user_message(text: String) -> ModelMessage {
    ModelMessage::User(UserMessage {
        content: UserContent::Text(text),
        timestamp: Utc::now().timestamp_millis(),
    })
}

const UI_STREAM_DELTA_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(45);
const UI_STREAM_DELTA_MAX_BUFFER_BYTES: usize = 2 * 1024;

const EXTENSION_CUSTOM_WIDGET_KEY: &str = "__pi_custom_overlay";
const EXTENSION_CUSTOM_MIN_WIDTH: usize = 20;
// Interactive slash commands may host long-running custom UIs (e.g. games).
// Keep the command budget long enough to avoid timing out active sessions.
const EXTENSION_INTERACTIVE_COMMAND_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StreamDeltaKind {
    Text,
    Thinking,
}

fn content_blocks_estimated_output_bytes(content: &[ContentBlock]) -> usize {
    content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.len(),
            ContentBlock::Thinking(thinking) => thinking.thinking.len(),
            ContentBlock::RedactedThinking(redacted) => redacted.data.len(),
            ContentBlock::Image(image) => image.data.len().saturating_add(image.mime_type.len()),
            ContentBlock::Media(media) => media
                .data
                .len()
                .saturating_add(media.mime_type.len())
                .saturating_add(media.name.as_ref().map_or(0, String::len)),
            ContentBlock::ToolCall(tool) => tool
                .id
                .len()
                .saturating_add(tool.name.len())
                .saturating_add(tool.arguments.to_string().len()),
        })
        .sum()
}

struct UiStreamDeltaBatcher {
    sender: mpsc::Sender<PiMsg>,
    pending: std::collections::VecDeque<PiMsg>,
    pending_bytes: usize,
    flush_interval: std::time::Duration,
    max_pending_bytes: usize,
    last_flush: std::time::Instant,
    frame_p99_us: Arc<AtomicU64>,
    pending_tool_update: Option<PiMsg>,
    pending_tool_update_bytes: usize,
    pending_tool_update_events: usize,
    last_tool_update_flush: std::time::Instant,
    /// Set once `AgentEnd` carried a provider error for this run (#209): the
    /// turn-end card is already in the transcript, so the task must not add
    /// a second `AgentError` block for the same failure.
    turn_error_surfaced: bool,
    retry_attempts: Option<(u32, u32)>,
    delivery_failed: bool,
    assistant_content: crate::model::AssistantContentCursor,
    assistant_content_failed: bool,
    assistant_content_terminal: bool,
}

impl UiStreamDeltaBatcher {
    #[cfg(test)]
    fn new(sender: mpsc::Sender<PiMsg>) -> Self {
        Self::new_with_frame_p99(sender, Arc::new(AtomicU64::new(0)))
    }

    fn new_with_frame_p99(sender: mpsc::Sender<PiMsg>, frame_p99_us: Arc<AtomicU64>) -> Self {
        let now = std::time::Instant::now();
        let flush_interval = UI_STREAM_DELTA_FLUSH_INTERVAL;
        Self {
            sender,
            pending: std::collections::VecDeque::new(),
            pending_bytes: 0,
            flush_interval,
            max_pending_bytes: UI_STREAM_DELTA_MAX_BUFFER_BYTES,
            // Prime the first delta flush so the UI shows immediate output.
            last_flush: now.checked_sub(flush_interval).unwrap_or(now),
            frame_p99_us,
            pending_tool_update: None,
            pending_tool_update_bytes: 0,
            pending_tool_update_events: 0,
            turn_error_surfaced: false,
            retry_attempts: None,
            delivery_failed: false,
            assistant_content: crate::model::AssistantContentCursor::default(),
            assistant_content_failed: false,
            assistant_content_terminal: false,
            last_tool_update_flush: now,
        }
    }

    fn reset_assistant_content(&mut self) {
        self.assistant_content.reset();
        self.assistant_content_failed = false;
        self.assistant_content_terminal = false;
    }

    fn project_assistant_content(
        &mut self,
        message: &crate::model::AssistantMessage,
        terminal: bool,
    ) {
        // Time-cap markers become visible only after their terminal save.
        // AgentEnd below owns that publication, including the failed-save case.
        if self.assistant_content_failed
            || self.assistant_content_terminal
            || crate::agent::time_cap_marker(message).is_some()
        {
            return;
        }
        let projected = if terminal {
            self.assistant_content.project_terminal(message)
        } else {
            self.assistant_content.project(message)
        };
        match projected {
            Ok(deltas) => {
                for delta in deltas {
                    match delta {
                        crate::model::AssistantContentDelta::Text(text) => {
                            self.push_delta(StreamDeltaKind::Text, text);
                        }
                        crate::model::AssistantContentDelta::Thinking(text) => {
                            self.push_delta(StreamDeltaKind::Thinking, text);
                        }
                        crate::model::AssistantContentDelta::Media(block) => {
                            let text = content_blocks_to_text(std::slice::from_ref(block));
                            self.push_delta(StreamDeltaKind::Text, &format!("\n{text}\n"));
                        }
                    }
                }
            }
            Err(error) => {
                self.assistant_content_failed = true;
                self.send_immediate(PiMsg::SystemNote(format!(
                    "Assistant output could not be displayed completely: {error}"
                )));
            }
        }
    }

    fn push_delta(&mut self, kind: StreamDeltaKind, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if let Some(last) = self.pending.back_mut() {
            match (kind, last) {
                (StreamDeltaKind::Text, PiMsg::TextDelta(text))
                | (StreamDeltaKind::Thinking, PiMsg::ThinkingDelta(text)) => {
                    text.push_str(delta);
                    self.pending_bytes += delta.len();
                    self.flush(false);
                    return;
                }
                _ => {}
            }
        }

        let msg = match kind {
            StreamDeltaKind::Text => PiMsg::TextDelta(delta.to_string()),
            StreamDeltaKind::Thinking => PiMsg::ThinkingDelta(delta.to_string()),
        };
        self.pending.push_back(msg);
        self.pending_bytes += delta.len();
        self.flush(false);
    }

    fn send_immediate(&mut self, msg: PiMsg) {
        if matches!(msg, PiMsg::ToolUpdate { .. }) {
            self.push_tool_update(msg);
            return;
        }
        self.flush_tool_update(true);
        self.pending.push_back(msg);
        self.flush(true);
    }

    const fn delta_bytes_for_msg(msg: &PiMsg) -> usize {
        match msg {
            PiMsg::TextDelta(text) | PiMsg::ThinkingDelta(text) => text.len(),
            _ => 0,
        }
    }

    fn push_tool_update(&mut self, msg: PiMsg) {
        let output_bytes = match &msg {
            PiMsg::ToolUpdate { content, .. } => content_blocks_estimated_output_bytes(content),
            _ => 0,
        };
        let pending_tool_output_bytes = self.pending_tool_update_bytes.saturating_add(output_bytes);
        let pending_tool_events = self.pending_tool_update_events.saturating_add(1);
        let decision = TuiPressureController::decide(
            self.frame_p99_us.load(Ordering::Relaxed),
            pending_tool_output_bytes,
            pending_tool_events,
        );

        if !decision.throttle_tool_updates {
            self.flush_tool_update(true);
            self.pending.push_back(msg);
            self.flush(true);
            return;
        }

        self.pending_tool_update = Some(msg);
        self.pending_tool_update_bytes = pending_tool_output_bytes;
        self.pending_tool_update_events = pending_tool_events;

        if pending_tool_events >= decision.max_pending_tool_events
            || self.pending_tool_update_bytes >= decision.max_pending_tool_output_bytes
            || self.last_tool_update_flush.elapsed() >= decision.flush_interval
        {
            self.flush_tool_update(true);
        }
    }

    fn enqueue_pending_tool_update(&mut self) {
        if let Some(msg) = self.pending_tool_update.take() {
            self.pending.push_back(msg);
            self.pending_tool_update_bytes = 0;
            self.pending_tool_update_events = 0;
            self.last_tool_update_flush = std::time::Instant::now();
        }
    }

    fn flush_tool_update(&mut self, force_channel_flush: bool) {
        self.enqueue_pending_tool_update();
        if force_channel_flush {
            self.flush(true);
        }
    }

    fn flush(&mut self, force: bool) {
        if force {
            self.enqueue_pending_tool_update();
        }

        if self.pending.is_empty() {
            return;
        }

        if !force
            && self.pending_bytes < self.max_pending_bytes
            && self.last_flush.elapsed() < self.flush_interval
        {
            return;
        }

        let mut sent_any = false;

        while let Some(msg) = self.pending.pop_front() {
            let delta_bytes = Self::delta_bytes_for_msg(&msg);
            match self.sender.try_send(msg) {
                Ok(()) => {
                    self.pending_bytes = self.pending_bytes.saturating_sub(delta_bytes);
                    sent_any = true;
                }
                Err(err) => {
                    match err {
                        mpsc::SendError::Full(msg) => {
                            self.pending.push_front(msg);
                        }
                        mpsc::SendError::Disconnected(_) | mpsc::SendError::Cancelled(_) => {
                            self.delivery_failed = true;
                            self.pending.clear();
                            self.pending_bytes = 0;
                        }
                    }
                    break;
                }
            }
        }

        if sent_any {
            self.last_flush = std::time::Instant::now();
        }
    }
}

fn build_agent_done_pi_msg(messages: &[ModelMessage], retry_attempts: Option<(u32, u32)>) -> PiMsg {
    let last = last_assistant_message(messages);
    let mut usage = Usage::default();
    for message in messages {
        if let ModelMessage::Assistant(assistant) = message {
            add_usage(&mut usage, &assistant.usage);
        }
    }
    let stop_reason = last
        .as_ref()
        .map_or(StopReason::Stop, |msg| msg.stop_reason);
    // #209: a provider failure ends the turn as a structured card (provider ·
    // HTTP status · retry status · bounded detail); aborts keep their plain
    // message so the "Request aborted" status stays untouched.
    let error_message = last.as_ref().and_then(|msg| {
        msg.error_message.as_ref().map(|raw| {
            if stop_reason == StopReason::Error {
                crate::error::ProviderErrorSummary::from_error_text(Some(&msg.provider), raw)
                    .turn_end_card(raw, retry_attempts)
            } else {
                raw.clone()
            }
        })
    });
    PiMsg::AgentDone {
        usage: Some(usage),
        stop_reason,
        error_message,
    }
}

#[allow(clippy::too_many_lines)]
fn dispatch_agent_event_to_ui(event: &AgentEvent, batcher: &mut UiStreamDeltaBatcher) {
    match event {
        AgentEvent::MessageStart {
            message: ModelMessage::Assistant(message),
        } => {
            batcher.reset_assistant_content();
            batcher.send_immediate(PiMsg::AssistantMessageStart);
            batcher.project_assistant_content(message, false);
        }
        AgentEvent::MessageEnd {
            message: ModelMessage::Assistant(message),
        } => {
            batcher.project_assistant_content(message, true);
            batcher.assistant_content_terminal = true;
            if !matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
                batcher.send_immediate(PiMsg::AssistantMessageStart);
            }
        }
        AgentEvent::AutoRetryStart {
            attempt,
            max_attempts,
            delay_ms,
            ..
        } => {
            batcher.reset_assistant_content();
            batcher.retry_attempts = Some((*attempt, *max_attempts));
            batcher.send_immediate(PiMsg::ProviderRecovery {
                message: format!(
                    "Retrying provider request ({attempt}/{max_attempts}) in {delay_ms} ms"
                ),
                model: None,
                discard_incomplete: true,
            });
        }
        AgentEvent::FailoverStart {
            from_provider,
            from_model,
            to_provider,
            to_model,
            ..
        } => {
            batcher.reset_assistant_content();
            batcher.send_immediate(PiMsg::ProviderRecovery {
                message: format!(
                    "Provider fallback: {from_provider}/{from_model} → {to_provider}/{to_model}"
                ),
                model: Some((to_provider.clone(), to_model.clone())),
                discard_incomplete: true,
            });
        }
        AgentEvent::FailoverEnd {
            provider,
            model,
            restored_primary: true,
            ..
        } => batcher.send_immediate(PiMsg::ProviderRecovery {
            message: format!("Primary model restored: {provider}/{model}"),
            model: Some((provider.clone(), model.clone())),
            discard_incomplete: false,
        }),
        AgentEvent::AutoCompactionStart { reason } => {
            batcher.send_immediate(PiMsg::SystemNote(format!("Compacting context: {reason}")));
        }
        AgentEvent::ManualCompactionStart { mode } => {
            let mode = mode.as_deref().unwrap_or("summary");
            batcher.send_immediate(PiMsg::SystemNote(format!("Compacting context: {mode}")));
        }
        AgentEvent::ManualCompactionEnd {
            aborted,
            skipped,
            error_message,
            ..
        } => {
            let message = if *aborted {
                "Compaction aborted".to_string()
            } else if skipped.unwrap_or(false) {
                "Compaction skipped: context is already small enough".to_string()
            } else if let Some(error) = error_message {
                format!("Compaction failed: {error}")
            } else {
                "Compaction complete".to_string()
            };
            batcher.send_immediate(PiMsg::SystemNote(message));
        }
        AgentEvent::PrewalkSwitched {
            provider,
            model,
            thinking,
        } => {
            batcher.send_immediate(PiMsg::ProviderRecovery {
                message: format!("Prewalk switched → {provider}/{model}:{thinking}"),
                model: Some((provider.clone(), model.clone())),
                discard_incomplete: false,
            });
        }
        AgentEvent::AdvisorNote { level, rationale } => {
            batcher.send_immediate(PiMsg::SystemNote(format!("[ADVISOR:{level}] {rationale}")));
        }
        AgentEvent::CostWarning { message, .. } => {
            batcher.send_immediate(PiMsg::SystemNote(message.clone()));
        }
        AgentEvent::MessageUpdate {
            assistant_message_event,
            ..
        } => {
            let terminal = matches!(
                assistant_message_event,
                AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
            );
            batcher.project_assistant_content(assistant_message_event.message(), terminal);
            batcher.assistant_content_terminal |= terminal;
        }
        AgentEvent::AgentStart { .. } => {
            batcher.reset_assistant_content();
            batcher.send_immediate(PiMsg::AgentStart);
        }
        AgentEvent::ToolExecutionStart {
            tool_name,
            tool_call_id,
            args,
        } => {
            batcher.send_immediate(PiMsg::ToolStart {
                name: tool_name.clone(),
                tool_id: tool_call_id.clone(),
            });
            // Surface *what* the tool was asked to do (e.g. the bash command
            // line) so the transcript is not just "Running bash ..." with an
            // anonymous output block.
            if let Some(summary) = tool_invocation_summary(tool_name, args) {
                batcher.send_immediate(PiMsg::ToolInvocation {
                    tool_id: tool_call_id.clone(),
                    summary,
                });
            }
        }
        AgentEvent::ToolExecutionUpdate {
            tool_name,
            tool_call_id,
            partial_result,
            ..
        } => {
            // out:// is promoted to assistant prose only by its successful
            // terminal result; updates may be coalesced or followed by an
            // execution failure and must not create duplicate replies.
            if tool_name == "write" && crate::tools::interim_response_text(partial_result).is_some()
            {
                return;
            }
            batcher.send_immediate(PiMsg::ToolUpdate {
                name: tool_name.clone(),
                tool_id: tool_call_id.clone(),
                content: partial_result.content.clone(),
                details: partial_result.details.clone(),
            });
        }
        AgentEvent::ToolExecutionEnd {
            tool_name,
            tool_call_id,
            is_error,
            result,
        } => {
            if tool_name == "write"
                && !is_error
                && let Some(text) = crate::tools::interim_response_text(result)
            {
                batcher.send_immediate(PiMsg::InterimResponse {
                    tool_id: tool_call_id.clone(),
                    text: text.to_string(),
                });
                return;
            }
            // Todo footer (bd-cv653.3.9): state-driven off the tool result's
            // todo_list.v1 details, never a side channel.
            if tool_name == "todo"
                && !is_error
                && let Some(details) = &result.details
                && details.get("schema").and_then(serde_json::Value::as_str)
                    == Some(crate::todo::TODO_LIST_SCHEMA)
            {
                batcher.send_immediate(PiMsg::TodoSummary {
                    summary: details
                        .get("summary")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                });
            }
            // The end result is the authoritative cumulative output. Send it
            // as a final ToolUpdate so the transcript block reflects the full
            // result even when intermediate updates were coalesced away (or
            // the tool never emitted streaming updates at all).
            batcher.send_immediate(PiMsg::ToolUpdate {
                name: tool_name.clone(),
                tool_id: tool_call_id.clone(),
                content: result.content.clone(),
                details: result.details.clone(),
            });
            batcher.send_immediate(PiMsg::ToolEnd {
                name: tool_name.clone(),
                tool_id: tool_call_id.clone(),
                is_error: *is_error,
                output: None,
            });
        }
        AgentEvent::AgentEnd {
            messages, error, ..
        } => {
            let mut done = build_agent_done_pi_msg(messages, batcher.retry_attempts);
            if let PiMsg::AgentDone {
                stop_reason,
                error_message,
                ..
            } = &mut done
            {
                // SDK AgentEnd follows persistence. A successful assistant
                // does not make a failed final save a successful turn.
                if let Some(error) = error
                    && *stop_reason != StopReason::Aborted
                {
                    *stop_reason = StopReason::Error;
                    if error_message.is_none() {
                        *error_message = Some(error.clone());
                    }
                }
                batcher.turn_error_surfaced = *stop_reason == StopReason::Error;
            }
            // This terminal event is held until the recoverable turn has
            // returned successfully and its owner is unlocked. Synthetic cap
            // messages have no streamed delta, so render their durable reason
            // here and distinguish them from a turn that may drain more work.
            if error.is_none()
                && let Some(last) = last_assistant_message(messages)
                && let Some(message) = crate::agent::time_cap_marker(last)
            {
                done = match done {
                    PiMsg::AgentDone { usage, .. } => PiMsg::AgentTimeCap {
                        usage,
                        message: message.to_string(),
                    },
                    other => other,
                };
            }
            batcher.send_immediate(done);
            batcher.assistant_content.reset();
            batcher.assistant_content_terminal = true;
        }
        _ => {}
    }
}

/// Whether the run already ended with a provider-error card via `AgentEnd`
/// (#209), so an `Err` from the agent loop must not be surfaced twice.
fn turn_error_already_surfaced(batcher: &Arc<StdMutex<UiStreamDeltaBatcher>>) -> bool {
    batcher
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .turn_error_surfaced
}

/// Strategy used to derive the head of a TUI tool card from its invocation.
///
/// This is the renderer registry promised by bd-cv653.9.2. Keeping the
/// registry separate from the rendering logic makes missing tool coverage a
/// testable condition instead of silently falling through to a generic card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolInvocationRenderer {
    Field(&'static str),
    FieldOrDefault {
        field: &'static str,
        default: &'static str,
    },
    Search {
        pattern: &'static str,
        scope: &'static str,
    },
    Action {
        action: &'static str,
        context: &'static [&'static str],
        default_action: Option<&'static str>,
    },
    Questions,
    Subagent,
    Mcp,
}

/// Resolve every native agent-facing tool to its card renderer. Mounted MCP
/// tools form a dynamic namespace and share one renderer; extension-defined
/// tools retain the extension/custom-renderer fallback.
fn tool_invocation_renderer(tool_name: &str) -> Option<ToolInvocationRenderer> {
    use ToolInvocationRenderer::{Action, Field, FieldOrDefault, Mcp, Questions, Search, Subagent};

    if tool_name
        .strip_prefix("mcp__")
        .is_some_and(|mounted| !mounted.is_empty())
    {
        return Some(Mcp);
    }

    Some(match tool_name {
        "bash" => Field("command"),
        "read" | "write" | "edit" | "hashline_edit" | "inspect_image" | "read_media" => {
            Field("path")
        }
        "ls" => FieldOrDefault {
            field: "path",
            default: ".",
        },
        "grep" | "find" | "ast_grep" => Search {
            pattern: "pattern",
            scope: "path",
        },
        "eval" => Field("code"),
        "web_search" | "recall" => Field("query"),
        "generate_image" => Field("prompt"),
        "tts" => Field("text"),
        "retain" => Field("content"),
        "reflect" => Field("question"),
        "learn" => Field("lesson"),
        "submit_plan" => Field("plan"),
        "jobs" => Action {
            action: "action",
            context: &["jobId"],
            default_action: None,
        },
        "hub" => Action {
            action: "op",
            context: &["name", "application"],
            default_action: None,
        },
        "security_scan" => Action {
            action: "op",
            context: &["sarifOut", "fingerprint", "baseline"],
            default_action: None,
        },
        "github" => Action {
            action: "op",
            context: &["repo", "number", "query", "run_id"],
            default_action: None,
        },
        "ast_edit" => Action {
            action: "action",
            context: &["path", "proposalId"],
            default_action: Some("stage"),
        },
        "lsp" => Action {
            action: "action",
            context: &["file", "symbol", "query", "method"],
            default_action: None,
        },
        "debug" => Action {
            action: "action",
            context: &["program", "file", "expression", "command"],
            default_action: None,
        },
        "computer" => Action {
            action: "action",
            context: &["output_path", "window_id", "display_id", "key"],
            default_action: None,
        },
        "browser" => Action {
            action: "action",
            context: &["url", "selector", "tab", "key", "output_path"],
            default_action: None,
        },
        "memory_edit" => Action {
            action: "op",
            context: &["id"],
            default_action: None,
        },
        "manage_skill" => Action {
            action: "op",
            context: &["name"],
            default_action: None,
        },
        "todo" => Action {
            action: "op",
            context: &["task", "phase"],
            default_action: None,
        },
        "xdev" => Action {
            action: "action",
            context: &["name"],
            default_action: None,
        },
        "ask" => Questions,
        "subagent" => Subagent,
        _ => return None,
    })
}

/// Compact, single-line description of what a tool invocation will do,
/// derived through the per-tool renderer registry (the bash command line,
/// file path, operation and target, first question, ...). A registered
/// renderer may still return `None` for malformed/incomplete arguments.
/// LOAD-BEARING VISIBILITY: `pub(super)` is re-exported as `pub(crate)` by
/// `src/interactive.rs` when `feature = "ftui"` is active (interactive_ftui
/// calls `crate::interactive::tool_invocation_summary`; bd-cv653.9.2).
#[allow(clippy::too_many_lines)]
pub fn tool_invocation_summary(tool_name: &str, args: &serde_json::Value) -> Option<String> {
    fn str_arg<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a str> {
        args.get(key).and_then(serde_json::Value::as_str)
    }

    fn nonblank_str_arg<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a str> {
        str_arg(args, key).filter(|value| !value.trim().is_empty())
    }
    /// First non-blank line only, collapsed to at most `max` characters.
    /// Control characters (incl. ESC) are dropped so a hostile or binary
    /// command string can never inject escape sequences into the transcript
    /// header, which bypasses the tool-output sanitizer.
    fn clip(text: &str, max: usize) -> String {
        let text = text.trim();
        let first_line = text.lines().next().unwrap_or("").trim_end();
        let mut out: String = first_line
            .chars()
            .filter(|c| !c.is_control() || *c == '\t')
            .take(max)
            .collect();
        if first_line.chars().count() > max || text.lines().count() > 1 {
            out.push('…');
        }
        out
    }

    fn scalar_arg(args: &serde_json::Value, key: &str) -> Option<String> {
        let value = args.get(key)?;
        match value {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Number(number) => Some(number.to_string()),
            serde_json::Value::Bool(value) => Some(value.to_string()),
            _ => None,
        }
    }

    fn action_summary(
        args: &serde_json::Value,
        action: &str,
        context: &[&str],
        default_action: Option<&str>,
        max: usize,
    ) -> Option<String> {
        let action = match str_arg(args, action) {
            Some(value) if !value.trim().is_empty() => value.trim(),
            Some(_) => return None,
            None => default_action?,
        };
        let detail = context
            .iter()
            .find_map(|key| scalar_arg(args, key))
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        Some(clip(
            &detail.map_or_else(
                || action.to_string(),
                |detail| format!("{action} · {detail}"),
            ),
            max,
        ))
    }

    const MAX: usize = 96;
    let summary = match tool_invocation_renderer(tool_name)? {
        ToolInvocationRenderer::Field(field) => clip(nonblank_str_arg(args, field)?, MAX),
        ToolInvocationRenderer::FieldOrDefault { field, default } => match args.get(field) {
            None | Some(serde_json::Value::Null) => default.to_string(),
            Some(serde_json::Value::String(value)) if value.trim().is_empty() => {
                default.to_string()
            }
            Some(serde_json::Value::String(value)) => clip(value, MAX),
            Some(_) => return None,
        },
        ToolInvocationRenderer::Search { pattern, scope } => {
            let pattern = nonblank_str_arg(args, pattern)?.trim();
            nonblank_str_arg(args, scope).map_or_else(
                || clip(pattern, MAX),
                |scope| clip(&format!("{pattern} in {}", scope.trim()), MAX),
            )
        }
        ToolInvocationRenderer::Action {
            action,
            context,
            default_action,
        } => action_summary(args, action, context, default_action, MAX)?,
        ToolInvocationRenderer::Questions => {
            let question = args
                .get("questions")?
                .as_array()?
                .first()?
                .get("question")?
                .as_str()
                .filter(|question| !question.trim().is_empty())?;
            clip(question, MAX)
        }
        ToolInvocationRenderer::Subagent => {
            let has_single = args.get("agent").is_some() || args.get("task").is_some();
            let has_tasks = args.get("tasks").is_some();
            let has_chain = args.get("chain").is_some();
            if usize::from(has_single) + usize::from(has_tasks) + usize::from(has_chain) != 1 {
                return None;
            }

            if has_single {
                let agent = nonblank_str_arg(args, "agent")?.trim();
                let task = nonblank_str_arg(args, "task")?.trim();
                clip(&format!("{agent}: {task}"), MAX)
            } else if has_tasks {
                let tasks = args.get("tasks")?.as_array()?;
                if tasks.is_empty() {
                    return None;
                }
                format!("{} parallel tasks", tasks.len())
            } else if has_chain {
                let chain = args.get("chain")?.as_array()?;
                if chain.is_empty() {
                    return None;
                }
                format!("{} chained tasks", chain.len())
            } else {
                return None;
            }
        }
        ToolInvocationRenderer::Mcp => {
            let mounted = tool_name.strip_prefix("mcp__")?;
            clip(&format!("MCP {}", mounted.replace("__", " · ")), MAX)
        }
    };
    if summary.is_empty() {
        None
    } else {
        Some(summary)
    }
}

async fn flush_ui_stream_batcher_with_backpressure(batcher: &StdMutex<UiStreamDeltaBatcher>) {
    let (sender, pending) = {
        let mut guard = match batcher.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.flush(true);
        if guard.pending.is_empty() {
            return;
        }
        let sender = guard.sender.clone();
        let pending = std::mem::take(&mut guard.pending);
        guard.pending_bytes = 0;
        drop(guard);
        (sender, pending)
    };

    let cx = Cx::for_request();
    for msg in pending {
        if sender.send(&cx, msg).await.is_err() {
            break;
        }
    }
}

/// A scoped listener for every prompt in one classic goal. Closing it under
/// the batcher's lock also fences callbacks already cloned by the SDK, so no
/// old output can arrive after the final report releases foreground admission.
struct GoalObservation {
    listeners: crate::sdk::EventListeners,
    subscription: crate::sdk::SubscriptionId,
    batcher: Arc<StdMutex<UiStreamDeltaBatcher>>,
    closed: Arc<AtomicBool>,
}

impl GoalObservation {
    fn attach(
        listeners: &crate::sdk::EventListeners,
        batcher: Arc<StdMutex<UiStreamDeltaBatcher>>,
        cancellation: GoalCancellation,
        compacting: Arc<AtomicBool>,
    ) -> Self {
        let closed = Arc::new(AtomicBool::new(false));
        let callback_closed = Arc::clone(&closed);
        let output = Arc::clone(&batcher);
        let subscription = listeners.subscribe(Arc::new(move |event| {
            let delivery_failed = {
                let mut output = output
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if callback_closed.load(Ordering::Acquire) {
                    return;
                }
                match &event {
                    AgentEvent::AutoCompactionStart { .. } => {
                        compacting.store(true, Ordering::SeqCst);
                    }
                    AgentEvent::AutoCompactionEnd { .. } => {
                        compacting.store(false, Ordering::SeqCst);
                    }
                    AgentEvent::AgentStart { .. } => output.retry_attempts = None,
                    _ => {}
                }
                dispatch_agent_event_to_ui(&event, &mut output);
                output.delivery_failed
            };
            if delivery_failed {
                cancellation.pause();
            }
        }));
        Self {
            listeners: listeners.clone(),
            subscription,
            batcher,
            closed,
        }
    }
}

impl Drop for GoalObservation {
    fn drop(&mut self) {
        {
            let _output = self
                .batcher
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.closed.store(true, Ordering::Release);
        }
        self.listeners.unsubscribe(self.subscription);
    }
}

enum SessionEventOwnership {
    Current,
    Stale,
    Busy,
}

/// Own the exact edited fork input before the task is spawned. A cancelled
/// region can drop that task without polling it, so recovery must not depend
/// on an async error handler or on capacity in the UI event channel.
struct ForkInputRecovery {
    request_id: uuid::Uuid,
    draft: Option<ForkDraft>,
    handed_off: Arc<AtomicBool>,
    returned: Arc<StdMutex<VecDeque<ReturnedForkInput>>>,
    events: mpsc::Sender<PiMsg>,
}

impl ForkInputRecovery {
    fn new(
        draft: ForkDraft,
        returned: Arc<StdMutex<VecDeque<ReturnedForkInput>>>,
        events: mpsc::Sender<PiMsg>,
    ) -> Self {
        Self {
            request_id: uuid::Uuid::new_v4(),
            draft: Some(draft),
            handed_off: Arc::default(),
            returned,
            events,
        }
    }
}

impl Drop for ForkInputRecovery {
    fn drop(&mut self) {
        if !self.handed_off.load(Ordering::Acquire)
            && let Some(draft) = self.draft.take()
        {
            self.returned
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push_back(ReturnedForkInput {
                    request_id: self.request_id,
                    draft,
                });
            // A full channel already has a wake pending. The payload remains
            // in the inbox even when this best-effort notification cannot fit.
            let _ = self.events.try_send(PiMsg::ForkInputReady);
        }
    }
}

impl PiApp {
    /// Leave the native payload owned by its session when another editor
    /// replaces the composer. This runs before private card/login input.
    pub(super) fn park_fork_draft(&mut self) {
        if let Some(mut draft) = self.fork_draft.take() {
            let text = self.input.value();
            draft.content = crate::session::edit_fork_content(&draft.content, &draft.text, &text);
            draft.text = text;
            self.parked_fork_drafts.push_front(draft);
            self.input.reset();
        }
    }

    pub(super) fn apply_parked_fork_draft(&mut self) {
        let returned = std::mem::take(
            &mut *self
                .returned_fork_inputs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for returned in returned {
            if self.active_fork_submission == Some(returned.request_id) {
                self.active_fork_submission = None;
                if self.displayed_session_id.as_deref()
                    == Some(returned.draft.owner_session_id.as_str())
                {
                    self.agent_state = AgentState::Idle;
                    self.abort_handle = None;
                    self.extension_streaming.store(false, Ordering::SeqCst);
                }
            }
            self.parked_fork_drafts.push_back(returned.draft);
        }
        if self.fork_draft.is_some()
            || !self.input.value().is_empty()
            || self.agent_state != AgentState::Idle
            || self.login_attempt.is_some()
            || self.has_pending_input_card()
            || self.active_input_card_kind.is_some()
            || self.tree_ui.is_some()
            || self.capability_prompt.is_some()
            || self.extension_custom_active
            || self.model_selection.is_some()
            || self.plan_request.is_some()
            || self.goal_invocation.is_some()
            || self.handoff_request_id.is_some()
            || self.mcp_auth_request_id.is_some()
        {
            return;
        }
        let Some(index) = self.parked_fork_drafts.iter().position(|draft| {
            self.displayed_session_id.as_deref() == Some(draft.owner_session_id.as_str())
                && matches!(
                    self.session_event_ownership(&draft.owner_session_id),
                    SessionEventOwnership::Current
                )
        }) else {
            return;
        };
        if let Some(draft) = self.parked_fork_drafts.remove(index) {
            self.input.set_value(&draft.text);
            self.input.focus();
            self.fork_draft = Some(draft);
            self.status_message = Some(
                "Forked message retains its original attachments. Edit the text and send; Ctrl+C clears this draft."
                    .to_string(),
            );
        }
    }

    fn session_event_ownership(&self, expected_session_id: &str) -> SessionEventOwnership {
        match self.session.try_lock() {
            Ok(session) if session.header.id == expected_session_id => {
                SessionEventOwnership::Current
            }
            Ok(_) => SessionEventOwnership::Stale,
            Err(_) => SessionEventOwnership::Busy,
        }
    }

    fn retry_busy_session_event(&mut self, event: PiMsg, attempts_remaining: u8) -> Option<Cmd> {
        let retry = session_event_retry_cmd(event, attempts_remaining);
        if retry.is_none() {
            // The Session lock is still contended, so ownership remains
            // unknowable. Exhaustion must be observable but non-destructive:
            // mutating even reset-specific state here would let a delayed
            // reset for session A idle or clear a live session-B turn.
            self.status_message =
                Some("Session remained busy; a delayed session update was not applied".to_string());
        }
        retry
    }

    /// Handle custom Pi messages from the agent.
    pub(super) fn handle_pi_message(&mut self, msg: PiMsg) -> Option<Cmd> {
        self.prune_expired_ask_cards();
        let result =
            self.handle_pi_message_with_session_retry(msg, SESSION_EVENT_LOCK_RETRY_ATTEMPTS);
        self.apply_parked_fork_draft();
        result
    }

    fn apply_confirmed_conversation_reset(
        &mut self,
        session_id: String,
        messages: Vec<ConversationMessage>,
        usage: Usage,
        status: Option<String>,
    ) {
        let is_replacement = self.displayed_session_id.as_deref() != Some(session_id.as_str());
        if is_replacement {
            self.program_resume.clear_session();
            self.park_fork_draft();
            self.active_fork_submission = None;
            // A draft captured before an old-session card belongs to
            // that session. Prevent the generic card drain below from
            // restoring it into the replacement session's editor.
            self.card_draft_snapshot = None;
        }
        // Compaction, fork, and session replacement are all terminal
        // boundaries for UI requests admitted by the previous turn.
        self.invalidate_input_cards_for_turn_end();
        self.displayed_session_id = Some(session_id);
        self.messages = messages;
        self.total_usage = usage;
        self.current_response.clear();
        self.current_thinking.clear();
        self.agent_state = AgentState::Idle;
        self.current_tool = None;
        self.current_tool_id = None;
        self.current_tool_summary.clear();
        self.abort_handle = None;
        if is_replacement {
            self.handoff_request_id = None;
            self.mcp_auth_request_id = None;
            self.model_selection = None;
            self.title_cancellation = None;
            self.plan_request = None;
            self.pending_inputs_paused_by_time_cap = false;
            self.pending_inputs_paused_by_model_selection = false;
            self.pending_inputs_paused_by_plan_control = false;
            self.title_requested = !self.messages.is_empty();
            self.todo_summary = None;
            self.retire_login();
            self.role_model_overrides.clear();
            self.tree_ui = None;
            self.extension_custom_active = false;
            self.extension_custom_key_queue.clear();
            self.extension_custom_overlay = None;
        }
        self.status_message = status;
        self.message_render_cache.clear();
        if let Err(message) = self.sync_runtime_selection_from_session_header() {
            self.status_message = Some(message);
        }
        self.scroll_to_bottom();
        self.input.focus();
    }

    fn finish_handoff_ui(&mut self) {
        self.handoff_request_id = None;
        self.abort_handle = None;
        self.agent_state = AgentState::Idle;
        self.current_tool = None;
        self.current_tool_id = None;
        self.current_tool_summary.clear();
        self.extension_compacting.store(false, Ordering::SeqCst);
    }

    #[allow(clippy::too_many_lines)]
    fn handle_pi_message_with_session_retry(
        &mut self,
        msg: PiMsg,
        attempts_remaining: u8,
    ) -> Option<Cmd> {
        let login_event_id = match &msg {
            PiMsg::OAuthDeviceFlowStarted { attempt_id, .. }
            | PiMsg::OAuthCallbackPoll { attempt_id }
            | PiMsg::OAuthCallbackReceived { attempt_id, .. }
            | PiMsg::LoginFinished { attempt_id, .. } => Some(attempt_id),
            _ => None,
        };
        if let Some(attempt_id) = login_event_id {
            let Some(attempt) = self
                .login_attempt
                .as_ref()
                .filter(|attempt| &attempt.id == attempt_id)
            else {
                return None;
            };
            match self.session_event_ownership(&attempt.session_id) {
                SessionEventOwnership::Current => {}
                SessionEventOwnership::Stale => {
                    self.retire_login();
                    return None;
                }
                SessionEventOwnership::Busy => {
                    if attempts_remaining == 0 {
                        // The attempt id still owns this login even though the
                        // source session cannot be inspected. Release that
                        // owner instead of stranding its listener or spinner.
                        self.retire_login();
                        self.status_message = Some(
                            "Login cancelled because the session remained busy; run /login again"
                                .to_string(),
                        );
                        return None;
                    }
                    return self.retry_busy_session_event(msg, attempts_remaining);
                }
            }
        }
        if let PiMsg::McpAuthFinished {
            request_id,
            message,
        } = msg
        {
            if self.mcp_auth_request_id.as_deref() != Some(request_id.as_str()) {
                return None;
            }
            self.mcp_auth_request_id = None;
            return self
                .handle_pi_message_with_session_retry(PiMsg::System(message), attempts_remaining);
        }
        if let PiMsg::GoalFinished {
            request_id,
            owner_session_id,
            message,
            pending,
        } = msg
        {
            if !self.goal_invocation.as_ref().is_some_and(|goal| {
                goal.id == request_id && goal.owner_session_id == owner_session_id
            }) || self.displayed_session_id.as_deref() != Some(owner_session_id.as_str())
            {
                return None;
            }
            self.goal_invocation = None;
            self.status_message = None;
            // A goal's final report is a review boundary. Returned native
            // payloads keep their captured blocks and cannot start more work.
            self.pending_inputs_paused_by_time_cap = true;
            for input in pending {
                let content = match input.content {
                    UserContent::Text(text) => vec![ContentBlock::Text(TextContent::new(text))],
                    UserContent::Blocks(content) => content,
                };
                self.pending_inputs
                    .push_back(PendingInput::ContentWithKeywordSource {
                        content,
                        keyword_scan_source: input.text,
                    });
            }
            self.vcs_info = super::read_vcs_info(&self.cwd);
            return self
                .handle_pi_message_with_session_retry(PiMsg::System(message), attempts_remaining);
        }
        let (msg, handoff_completion) = match msg {
            PiMsg::HandoffFinished { request_id, event } => {
                if self.handoff_request_id.as_deref() != Some(request_id.as_str()) {
                    return None;
                }
                (*event, Some(request_id))
            }
            msg => (msg, None),
        };
        if handoff_completion.is_some() && !matches!(&msg, PiMsg::ConversationReset { .. }) {
            self.finish_handoff_ui();
        }
        // These unscoped completions may have been queued by an older
        // operation. Session replacement already requires the agent owner,
        // which the goal holds; a late display reset must not bypass it.
        if (self.goal_invocation.is_some() || self.plan_request.is_some())
            && matches!(
                &msg,
                PiMsg::ConversationReset { .. }
                    | PiMsg::RetryContentCommitted { .. }
                    | PiMsg::BashResult { .. }
            )
        {
            return None;
        }
        match msg {
            PiMsg::ExtensionUiRequestTracked { .. }
            | PiMsg::ExtensionUiRequestRetired { .. }
            | PiMsg::HandoffFinished { .. }
            | PiMsg::CompactionFinished { .. }
            | PiMsg::McpAuthFinished { .. }
            | PiMsg::GoalFinished { .. }
            | PiMsg::BashFinished { .. } => return None,
            PiMsg::System(message) | PiMsg::AgentError(message)
                if self.handoff_request_id.is_some()
                    || self.mcp_auth_request_id.is_some()
                    || self.plan_request.is_some()
                    || self.goal_invocation.is_some()
                    || self.bash_running
                    || self.login_attempt.is_some() =>
            {
                // Background notices cannot release an operator request's
                // abort handle or admit another foreground operation.
                self.messages
                    .push(ConversationMessage::new(MessageRole::System, message, None));
                self.scroll_to_bottom();
            }
            PiMsg::AgentStart => {
                self.retire_login();
                self.agent_state = AgentState::Processing;
                self.current_response.clear();
                self.current_thinking.clear();
                self.current_assistant_start = (0, 0);
                self.discard_incomplete_on_next_assistant = false;
                self.extension_streaming.store(true, Ordering::SeqCst);
            }
            PiMsg::AssistantMessageStart => {
                if self.discard_incomplete_on_next_assistant {
                    self.current_response
                        .truncate(self.current_assistant_start.0);
                    self.current_thinking
                        .truncate(self.current_assistant_start.1);
                    self.discard_incomplete_on_next_assistant = false;
                }
                self.current_assistant_start =
                    (self.current_response.len(), self.current_thinking.len());
            }
            PiMsg::ProviderRecovery {
                message,
                model,
                discard_incomplete,
            } => {
                self.discard_incomplete_on_next_assistant |= discard_incomplete;
                if let Some((provider, model_id)) = model {
                    let spec = format!("{provider}/{model_id}");
                    if let Some(entry) =
                        crate::failover::resolve_chain_spec(&spec, &self.available_models)
                    {
                        self.model_entry = entry.clone();
                        if let Ok(mut shared) = self.model_entry_shared.lock() {
                            *shared = entry;
                        }
                    }
                    self.model = spec;
                }
                self.status_message = Some(message.clone());
                self.messages
                    .push(ConversationMessage::new(MessageRole::System, message, None));
                self.scroll_to_bottom();
            }
            PiMsg::RunPending => {
                return self.run_next_pending();
            }
            PiMsg::EnqueuePendingInput { session_id, input } => {
                if self.agent_state != AgentState::Idle && self.plan_request.is_none() {
                    return None;
                }
                match self.session_event_ownership(&session_id) {
                    SessionEventOwnership::Current => {}
                    SessionEventOwnership::Stale => return None,
                    SessionEventOwnership::Busy => {
                        return self.retry_busy_session_event(
                            PiMsg::EnqueuePendingInput { session_id, input },
                            attempts_remaining,
                        );
                    }
                }
                self.pending_inputs.push_back(input);
                if self.agent_state == AgentState::Idle {
                    return self.run_next_pending();
                }
            }
            PiMsg::SessionEventRetry {
                event,
                attempts_remaining,
            } => {
                if matches!(event.as_ref(), PiMsg::SessionEventRetry { .. }) {
                    self.status_message =
                        Some("Rejected nested session-event retry envelope".to_string());
                    return None;
                }
                return self.handle_pi_message_with_session_retry(*event, attempts_remaining);
            }
            // UiShutdown: internal signal for shutting down the async→UI
            // bridge; should not normally reach the UI event loop, but handle
            // it defensively. TerminalTitle: driver-pushed title updates are
            // an ftui affordance (issue #200) — the charmed stack re-emits
            // the terminal title from render_header every frame.
            PiMsg::UiShutdown
            | PiMsg::TerminalTitle(_)
            | PiMsg::TerminalResume { .. }
            | PiMsg::AutocompleteCatalog(_)
            | PiMsg::ModelCatalog(_)
            | PiMsg::ResourcesReloadedWithCatalog { .. }
            | PiMsg::LoginPending { .. }
            | PiMsg::StatusSnapshot(_)
            | PiMsg::UserInputSubmitted { .. }
            | PiMsg::MessagePicker { .. } => {}
            #[cfg(feature = "ftui")]
            PiMsg::Settings { .. }
            | PiMsg::FtuiToolProgress(_)
            | PiMsg::RestorePreparedInput(_)
            | PiMsg::PreparedInputFinished { .. } => {}
            PiMsg::AutocompleteRefresh => {
                self.autocomplete.provider.refresh_background();
                return Self::autocomplete_refresh_cmd();
            }
            PiMsg::TextDelta(text) => {
                self.current_response.push_str(&text);
                // While tail-following, `view()` computes the bottom slice
                // directly, so we can skip full viewport rebuilds on every
                // token to reduce redraw jitter.
                if !self.follow_stream_tail {
                    self.refresh_conversation_viewport(false);
                }
            }
            PiMsg::ThinkingDelta(text) => {
                self.current_thinking.push_str(&text);
                if !self.follow_stream_tail {
                    self.refresh_conversation_viewport(false);
                }
            }
            PiMsg::ToolStart { name, tool_id } => {
                self.agent_state = AgentState::ToolRunning;
                self.current_tool = Some(name);
                // The status row looks its summary up by THIS id; the map
                // keeps sibling summaries alive for parallel batches (all
                // ToolStart/ToolInvocation events arrive up front).
                self.current_tool_id = Some(tool_id);
                self.tool_progress = Some(ToolProgress::new());
                self.pending_tool_output = None;
            }
            PiMsg::ToolInvocation { tool_id, summary } => {
                self.current_tool_summary.insert(tool_id, summary);
            }
            PiMsg::ToolUpdate {
                name,
                tool_id,
                content,
                details,
            } => {
                // Update progress metrics from details if present.
                if let Some(ref mut progress) = self.tool_progress {
                    progress.update_from_details(details.as_ref());
                } else {
                    let mut progress = ToolProgress::new();
                    progress.update_from_details(details.as_ref());
                    self.tool_progress = Some(progress);
                }
                if let Some(output) = format_tool_output(
                    &content,
                    details.as_ref(),
                    self.config.terminal_show_images(),
                ) {
                    // Include the invocation (e.g. the bash command) in the
                    // transcript header so the reader can see what ran, not
                    // just its output. Matched by tool_id so interleaved
                    // (parallel) tool events cannot stamp one tool's command
                    // onto another tool's output block.
                    let invocation = self.current_tool_summary.get(&tool_id);
                    self.pending_tool_output = Some(invocation.map_or_else(
                        || format!("Tool {name} output:\n{output}"),
                        |invocation| {
                            let prefix = if name == "bash" { "$ " } else { "→ " };
                            format!("Tool {name} output:\n{prefix}{invocation}\n{output}")
                        },
                    ));
                }
            }
            PiMsg::ToolEnd { tool_id, .. } => {
                self.agent_state = AgentState::Processing;
                self.current_tool = None;
                // Drop only THIS tool's summary; interleaved siblings keep
                // theirs until their own ToolEnd.
                self.current_tool_summary.remove(&tool_id);
                if self.current_tool_id.as_deref() == Some(tool_id.as_str()) {
                    self.current_tool_id = None;
                }
                self.tool_progress = None;
                if let Some(output) = self.pending_tool_output.take() {
                    self.messages.push(ConversationMessage::tool(output));
                    // Respect the user's scroll position: only snap to the
                    // bottom when they were already following the tail.
                    // Yanking a scrolled-up reader down on every tool
                    // completion made long tool-heavy turns unreadable.
                    let follow_tail = self.follow_stream_tail;
                    self.refresh_conversation_viewport(follow_tail);
                }
            }
            PiMsg::InterimResponse { tool_id, text } => {
                // Commit preceding narration before the interim reply, so a
                // later model response or retry cannot move it out of order.
                if !self.current_response.is_empty() || !self.current_thinking.is_empty() {
                    self.messages.push(ConversationMessage::new(
                        MessageRole::Assistant,
                        std::mem::take(&mut self.current_response),
                        (!self.current_thinking.is_empty())
                            .then(|| std::mem::take(&mut self.current_thinking)),
                    ));
                    self.current_assistant_start = (0, 0);
                    self.discard_incomplete_on_next_assistant = false;
                }
                self.current_tool_summary.remove(&tool_id);
                if self.current_tool_id.as_deref() == Some(tool_id.as_str()) {
                    self.current_tool = None;
                    self.current_tool_id = None;
                    self.tool_progress = None;
                    self.pending_tool_output = None;
                    self.agent_state = AgentState::Processing;
                }
                self.messages.push(ConversationMessage::new(
                    MessageRole::Assistant,
                    super::tool_render::sanitize_terminal_text(&text).into_owned(),
                    None,
                ));
                self.refresh_conversation_viewport(self.follow_stream_tail);
            }
            PiMsg::TodoSummary { summary } => {
                self.todo_summary = summary;
            }
            PiMsg::AskUiRequest(request) => {
                if self
                    .ask_tool
                    .as_ref()
                    .is_some_and(|tool| !tool.channel_ui_request_is_pending(&request.id))
                {
                    return None;
                }
                self.input_card_order.push_back(InputCardKind::Ask);
                self.ask_ui_queue.push_back(request);
                self.advance_ask_ui_queue();
            }
            terminal @ (PiMsg::AgentDone { .. } | PiMsg::AgentTimeCap { .. }) => {
                let (usage, stop_reason, error_message, time_cap_message) = match terminal {
                    PiMsg::AgentDone {
                        usage,
                        stop_reason,
                        error_message,
                    } => (usage, stop_reason, error_message, None),
                    PiMsg::AgentTimeCap { usage, message } => {
                        (usage, StopReason::Stop, None, Some(message))
                    }
                    _ => return None,
                };
                let title_eligible = stop_reason == StopReason::Stop
                    && error_message.is_none()
                    && time_cap_message.is_none();
                // Snapshot follow-tail *before* we mutate conversation state so
                // we preserve the user's scroll intent.
                let follow_tail = self.follow_stream_tail;

                // Finalize the response: move streaming buffers into the
                // permanent message list and clear them so they are not
                // double-rendered by build_conversation_content().
                let had_response =
                    !self.current_response.is_empty() || !self.current_thinking.is_empty();
                if had_response {
                    self.messages.push(ConversationMessage::new(
                        MessageRole::Assistant,
                        std::mem::take(&mut self.current_response),
                        if self.current_thinking.is_empty() {
                            None
                        } else {
                            Some(std::mem::take(&mut self.current_thinking))
                        },
                    ));
                }
                // Defensively clear both buffers even if they were already
                // taken — this prevents a stale streaming section from
                // appearing in the next view() frame.
                self.current_response.clear();
                self.current_thinking.clear();
                self.current_assistant_start = (0, 0);
                self.discard_incomplete_on_next_assistant = false;

                // Update usage
                if let Some(ref u) = usage {
                    add_usage(&mut self.total_usage, u);
                }

                if self.handoff_request_id.is_some()
                    || self.mcp_auth_request_id.is_some()
                    || self.goal_invocation.is_some()
                    || self.plan_request.is_some()
                    || self.bash_running
                {
                    // A delayed terminal from an earlier turn may finalize its
                    // display, but it does not own this handoff's cancellation
                    // handle, hook dialogs, or foreground admission state.
                    if let Some(message) = time_cap_message {
                        self.pending_inputs_paused_by_time_cap = true;
                        self.messages.push(ConversationMessage::new(
                            MessageRole::System,
                            message,
                            None,
                        ));
                    } else if let Some(message) = error_message {
                        self.messages.push(ConversationMessage::new(
                            MessageRole::System,
                            message,
                            None,
                        ));
                    }
                    if self.goal_invocation.is_some() {
                        // Each bounded goal prompt can finish independently;
                        // only GoalFinished releases the whole invocation.
                        self.agent_state = AgentState::Processing;
                        self.current_tool = None;
                        self.current_tool_id = None;
                        self.current_tool_summary.clear();
                        self.extension_compacting.store(false, Ordering::SeqCst);
                        self.invalidate_input_cards_for_turn_end();
                    }
                    self.refresh_conversation_viewport(follow_tail);
                    return None;
                }

                self.program_status.resting =
                    TerminalStatus::after_turn(stop_reason, error_message.is_some());
                self.active_fork_submission = None;
                self.agent_state = AgentState::Idle;
                self.current_tool = None;
                self.current_tool_id = None;
                self.current_tool_summary.clear();
                self.abort_handle = None;
                self.extension_streaming.store(false, Ordering::SeqCst);
                self.extension_compacting.store(false, Ordering::SeqCst);

                // Refresh VCS info (may have changed during tool execution)
                self.vcs_info = super::read_vcs_info(&self.cwd);

                if stop_reason == StopReason::Aborted {
                    self.status_message = Some("Request aborted".to_string());
                } else if let Some(message) = time_cap_message.as_ref() {
                    self.pending_inputs_paused_by_time_cap = true;
                    self.status_message = Some(message.clone());
                    self.messages.push(ConversationMessage::new(
                        MessageRole::System,
                        message.clone(),
                        None,
                    ));
                } else if stop_reason == StopReason::Error {
                    let message = error_message.unwrap_or_else(|| "Request failed".to_string());
                    // The status bar is one line: show the headline there and
                    // the full card in the transcript. The card is pushed even
                    // when partial text streamed first (#209) — a mid-stream
                    // 503 used to leave only the status line behind, which is
                    // invisible once anything else overwrites it.
                    self.status_message = message.lines().next().map(str::to_string);
                    let content = if message.starts_with("Provider error:") {
                        message
                    } else {
                        format!("Error: {message}")
                    };
                    self.messages.push(ConversationMessage {
                        role: MessageRole::System,
                        content,
                        thinking: None,
                        collapsed: false,
                    });
                }

                // Re-focus input BEFORE syncing the viewport — focus()
                // can change the input height, and the viewport offset
                // calculation depends on view_effective_conversation_height()
                // which accounts for the input area.
                self.input.focus();

                // Sync the viewport so the finalized (markdown-rendered)
                // message is visible. This is critical: without it the
                // viewport's stored content would still reflect the raw
                // streaming text, causing the final message to appear
                // overwritten or missing.
                self.refresh_conversation_viewport(follow_tail);

                // The task prepares from the live Agent after its complete
                // turn has settled, including persistence and recovery.
                if title_eligible {
                    self.maybe_request_session_title();
                }
                // bd-1qol9: terminal/abort cleanup invalidates every card
                // from this turn BEFORE idle input or RunPending runs.
                self.invalidate_input_cards_for_turn_end();

                if !self.pending_inputs_paused_by_time_cap
                    && !self.pending_inputs_paused_by_model_selection
                    && self.model_selection.is_none()
                    && !self.pending_inputs.is_empty()
                {
                    return Some(Cmd::new(|| Message::new(PiMsg::RunPending)));
                }
            }
            PiMsg::SessionTitleSuggestion {
                owner_session_id,
                title,
            } => {
                // Persistence happens under the AgentSession owner before
                // this notification. Never turn an event into an unsaved name.
                if self.save_enabled {
                    let session = Arc::clone(&self.session);
                    match session.try_lock() {
                        Ok(guard)
                            if guard.header.id == owner_session_id
                                && guard.get_name().as_deref() == Some(title.as_str()) =>
                        {
                            drop(guard);
                            self.status_message = Some(format!("Session named: {title}"));
                        }
                        Ok(_) => {}
                        Err(_) => {
                            return self.retry_busy_session_event(
                                PiMsg::SessionTitleSuggestion {
                                    owner_session_id,
                                    title,
                                },
                                attempts_remaining,
                            );
                        }
                    }
                }
            }
            PiMsg::AgentError(error) => {
                self.program_status.resting = TerminalStatus::Error;
                self.active_fork_submission = None;
                self.current_response.clear();
                self.current_thinking.clear();
                let content = if error.contains('\n') || error.starts_with("Error:") {
                    error
                } else {
                    format!("Error: {error}")
                };
                self.messages.push(ConversationMessage {
                    role: MessageRole::System,
                    content,
                    thinking: None,
                    collapsed: false,
                });
                self.agent_state = AgentState::Idle;
                self.current_tool = None;
                self.current_tool_id = None;
                self.current_tool_summary.clear();
                self.abort_handle = None;
                self.extension_streaming.store(false, Ordering::SeqCst);
                self.extension_compacting.store(false, Ordering::SeqCst);
                self.input.focus();
                // bd-1qol9: an errored turn cancels its outstanding cards.
                self.invalidate_input_cards_for_turn_end();
                self.refresh_conversation_viewport(true);

                if !self.pending_inputs.is_empty() {
                    return Some(Cmd::new(|| Message::new(PiMsg::RunPending)));
                }
            }
            PiMsg::CredentialUpdated { request_id } => {
                let Some(request) = self
                    .pending_credential_sync
                    .as_ref()
                    .filter(|request| request.id == request_id)
                    .cloned()
                else {
                    return None;
                };
                let current = self
                    .session_action_admission
                    .origin_source()
                    .accepts(&request.origin);
                match self.sync_active_provider_credentials(true) {
                    super::commands::CredentialSyncOutcome::Applied => {
                        if current
                            && self.model_selection.is_none()
                            && !self.pending_inputs.is_empty()
                        {
                            return Some(Cmd::new(|| Message::new(PiMsg::RunPending)));
                        }
                    }
                    super::commands::CredentialSyncOutcome::Busy => {
                        if attempts_remaining == 0 {
                            if current {
                                self.status_message = Some(format!(
                                    "{} The session is still busy; credential refresh is retained and will be retried before sending input.",
                                    request.status_prefix
                                ));
                            }
                            return None;
                        }
                        return self.retry_busy_session_event(
                            PiMsg::CredentialUpdated { request_id },
                            attempts_remaining,
                        );
                    }
                    super::commands::CredentialSyncOutcome::Blocked => {}
                }
            }
            PiMsg::UpdateLastUserMessage(content) => {
                if let Some(message) = self
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|message| message.role == MessageRole::User)
                {
                    message.content = content;
                }
                self.scroll_to_bottom();
            }
            PiMsg::System(message) => {
                self.messages.push(ConversationMessage {
                    role: MessageRole::System,
                    content: message,
                    thinking: None,
                    collapsed: false,
                });
                self.agent_state = AgentState::Idle;
                self.current_tool = None;
                self.current_tool_id = None;
                self.current_tool_summary.clear();
                self.abort_handle = None;
                self.extension_streaming.store(false, Ordering::SeqCst);
                self.extension_compacting.store(false, Ordering::SeqCst);
                // bd-1qol9: hard reset also cancels outstanding cards.
                self.invalidate_input_cards_for_turn_end();
                self.scroll_to_bottom();
                self.input.focus();

                if !self.pending_inputs.is_empty() {
                    return Some(Cmd::new(|| Message::new(PiMsg::RunPending)));
                }
            }
            PiMsg::SystemNote(message) => {
                self.messages.push(ConversationMessage {
                    role: MessageRole::System,
                    content: message,
                    thinking: None,
                    collapsed: false,
                });
                self.scroll_to_bottom();
            }
            PiMsg::ReviewFinished {
                owner_session_id,
                request_id,
                message,
            } => {
                if self.review_request_id.as_deref() != Some(request_id.as_str()) {
                    return None;
                }
                match self.session_event_ownership(&owner_session_id) {
                    SessionEventOwnership::Current => {}
                    SessionEventOwnership::Stale => {
                        self.review_request_id = None;
                        return None;
                    }
                    SessionEventOwnership::Busy => {
                        return self.retry_busy_session_event(
                            PiMsg::ReviewFinished {
                                owner_session_id,
                                request_id,
                                message,
                            },
                            attempts_remaining,
                        );
                    }
                }
                self.review_request_id = None;
                return self.handle_pi_message_with_session_retry(
                    PiMsg::System(message),
                    attempts_remaining,
                );
            }
            PiMsg::PlanCommandFinished {
                owner_session_id,
                request_id,
                message,
            } => {
                let Some(request) = self.plan_request.as_ref().filter(|request| {
                    request.id == request_id && request.owner_session_id == owner_session_id
                }) else {
                    return None;
                };
                if self.displayed_session_id.as_deref() != Some(owner_session_id.as_str())
                    || !self
                        .session_action_admission
                        .origin_source()
                        .accepts(&request.origin)
                {
                    self.plan_request = None;
                    return None;
                }
                let selection = (|| {
                    let agent = self.agent.try_lock().ok()?;
                    let session = self.session.try_lock().ok()?;
                    Some((
                        session.header.id == owner_session_id
                            && self
                                .session_action_admission
                                .origin_source()
                                .accepts(&request.origin),
                        agent.handle.model(),
                        agent.handle.session().current_model_entry(),
                    ))
                })();
                let Some((is_current, (provider, model), entry)) = selection else {
                    if attempts_remaining == 0 {
                        self.plan_request = None;
                        self.agent_state = AgentState::Idle;
                        self.messages.push(ConversationMessage::new(
                            MessageRole::System,
                            message,
                            None,
                        ));
                        self.status_message = Some(
                            "Plan control finished; the busy session prevented a model display refresh"
                                .to_string(),
                        );
                        self.scroll_to_bottom();
                        return None;
                    }
                    return self.retry_busy_session_event(
                        PiMsg::PlanCommandFinished {
                            owner_session_id,
                            request_id,
                            message,
                        },
                        attempts_remaining,
                    );
                };
                self.plan_request = None;
                if !is_current {
                    return None;
                }
                self.model = format!("{provider}/{model}");
                if let Some(entry) = entry {
                    self.model_entry = entry.clone();
                    if let Ok(mut shared) = self.model_entry_shared.lock() {
                        *shared = entry;
                    }
                }
                self.agent_state = AgentState::Idle;
                self.status_message = None;
                self.messages
                    .push(ConversationMessage::new(MessageRole::System, message, None));
                self.scroll_to_bottom();
                // Plan approval is a review boundary, never an instruction to
                // drain a queued prompt into an execution turn.
                return None;
            }
            PiMsg::ModelSelectionFinished { request_id, error } => {
                let Some(request) = self
                    .model_selection
                    .as_ref()
                    .filter(|request| request.id == request_id)
                    .cloned()
                else {
                    return None;
                };
                if !self
                    .session_action_admission
                    .origin_source()
                    .accepts(&request.origin)
                {
                    self.model_selection = None;
                    return None;
                }
                let selection: std::result::Result<_, ()> = (|| {
                    let agent = self.agent.try_lock().map_err(|_| ())?;
                    let session = self.session.try_lock().map_err(|_| ())?;
                    if session.header.id != request.owner_session_id
                        || !self
                            .session_action_admission
                            .origin_source()
                            .accepts(&request.origin)
                    {
                        return Ok(None);
                    }
                    let native_model = agent.handle.model();
                    let registry = agent
                        .handle
                        .session()
                        .model_registry_snapshot()
                        .ok()
                        .flatten();
                    let catalog = registry
                        .as_deref()
                        .map_or(&[][..], crate::models::ModelRegistry::models);
                    let durable_matches_native = session
                        .effective_model_for_current_path()
                        .is_none_or(|(provider, model)| {
                            crate::models::model_identities_match(
                                catalog,
                                &native_model.0,
                                &native_model.1,
                                &provider,
                                &model,
                            )
                        });
                    let thinking = agent.handle.thinking_level().unwrap_or_default();
                    let durable_matches_native = durable_matches_native
                        && (request.thinking_only.is_none()
                            || error.is_some()
                            || session.effective_thinking_level_for_current_path()
                                == Some(thinking.to_string()));
                    Ok(Some((
                        native_model,
                        agent.handle.session().current_model_entry(),
                        thinking,
                        durable_matches_native,
                    )))
                })();
                let ((provider, model), entry, thinking, durable_matches_native) = match selection {
                    Ok(Some(selection)) => selection,
                    Ok(None) => {
                        self.model_selection = None;
                        return None;
                    }
                    Err(()) if attempts_remaining == 0 => {
                        self.model_selection = None;
                        self.pending_inputs_paused_by_model_selection = true;
                        self.status_message = Some(
                            "Model selection finished; the busy session prevented a display refresh"
                                .to_string(),
                        );
                        return None;
                    }
                    Err(()) => {
                        return self.retry_busy_session_event(
                            PiMsg::ModelSelectionFinished { request_id, error },
                            attempts_remaining,
                        );
                    }
                };
                self.model_selection = None;
                if !durable_matches_native {
                    // An extension may persist a newer selection without
                    // refreshing the native provider or sending a UI event.
                    // Do not announce this superseded result or claim queued work.
                    self.pending_inputs_paused_by_model_selection = true;
                    self.status_message = Some(
                        "Model selection was superseded by a newer session selection; queued input is paused"
                            .to_string(),
                    );
                    return None;
                }
                // Failed selection must not send retained work to the old model.
                // A successful selection does not renew an exhausted turn budget.
                self.pending_inputs_paused_by_model_selection = error.is_some();
                if error.is_none() || entry.is_some() {
                    self.model = format!("{provider}/{model}");
                }
                let requested_is_current = provider
                    .eq_ignore_ascii_case(&request.selected.model.provider)
                    && model.eq_ignore_ascii_case(&request.selected.model.id)
                    && request.thinking_only.is_none_or(|requested| {
                        entry
                            .as_ref()
                            .unwrap_or(&request.selected)
                            .clamp_thinking_level(requested)
                            == thinking
                    });
                if let Some(entry) = entry {
                    self.model_entry = entry.clone();
                    if let Ok(mut shared) = self.model_entry_shared.lock() {
                        *shared = entry.clone();
                    }
                    if error.is_none() && requested_is_current && request.thinking_only.is_none() {
                        if !self
                            .available_models
                            .iter()
                            .any(|existing| super::commands::model_entry_matches(existing, &entry))
                        {
                            self.available_models.push(entry.clone());
                        }
                        self.dispatch_model_select_event(
                            &entry,
                            Some(&request.previous),
                            &request.source,
                        );
                    }
                }
                let message = error.map_or_else(
                    || {
                        if request.thinking_only.is_some() {
                            if requested_is_current {
                                return format!("Thinking level: {thinking}");
                            }
                            return format!(
                                "Thinking selection finished; current thinking level: {thinking}"
                            );
                        }
                        if requested_is_current {
                            let selected = format!(
                                "Switched model: {}",
                                self.model_entry.model.display_label()
                            );
                            if let Some(prefix) = request.status_prefix.as_deref() {
                                format!("{prefix} {selected}")
                            } else {
                                selected
                            }
                        } else {
                            format!("Model selection finished; current model: {}", self.model)
                        }
                    },
                    |error| {
                        if request.thinking_only.is_some() {
                            format!("Thinking change failed: {error}")
                        } else {
                            format!("Model switch failed: {error}")
                        }
                    },
                );
                self.status_message = Some(message.clone());
                self.messages
                    .push(ConversationMessage::new(MessageRole::System, message, None));
                self.scroll_to_bottom();
                if !self.pending_inputs_paused_by_time_cap
                    && !self.pending_inputs_paused_by_model_selection
                    && !self.pending_inputs.is_empty()
                {
                    return Some(Cmd::new(|| Message::new(PiMsg::RunPending)));
                }
            }
            PiMsg::SessionModelChanged {
                owner_session_id,
                message,
            } => {
                let selection: std::result::Result<_, ()> = (|| {
                    let agent = self.agent.try_lock().map_err(|_| ())?;
                    let session = self.session.try_lock().map_err(|_| ())?;
                    if session.header.id != owner_session_id {
                        return Ok(None);
                    }
                    Ok(Some((
                        agent.handle.model(),
                        agent.handle.session().current_model_entry(),
                    )))
                })();
                let ((provider, model), entry) = match selection {
                    Ok(Some(selection)) => selection,
                    Ok(None) => return None,
                    Err(()) => {
                        return self.retry_busy_session_event(
                            PiMsg::SessionModelChanged {
                                owner_session_id,
                                message,
                            },
                            attempts_remaining,
                        );
                    }
                };
                self.model = format!("{provider}/{model}");
                if let Some(entry) = entry {
                    self.model_entry = entry.clone();
                    if let Ok(mut shared) = self.model_entry_shared.lock() {
                        *shared = entry;
                    }
                }
                self.status_message = Some(message.clone());
                self.messages
                    .push(ConversationMessage::new(MessageRole::System, message, None));
                self.scroll_to_bottom();
            }
            PiMsg::SessionSystemNote {
                owner_session_id,
                message,
            } => {
                match self.session_event_ownership(&owner_session_id) {
                    SessionEventOwnership::Current => {}
                    SessionEventOwnership::Stale => return None,
                    SessionEventOwnership::Busy => {
                        return self.retry_busy_session_event(
                            PiMsg::SessionSystemNote {
                                owner_session_id,
                                message,
                            },
                            attempts_remaining,
                        );
                    }
                }
                self.messages.push(ConversationMessage {
                    role: MessageRole::System,
                    content: message,
                    thinking: None,
                    collapsed: false,
                });
                self.scroll_to_bottom();
            }
            PiMsg::BashResult { display } => {
                self.bash_running = false;
                self.abort_handle = None;
                self.status_message = None;
                self.current_tool = None;
                self.current_tool_id = None;
                self.current_tool_summary.clear();
                self.agent_state = AgentState::Idle;
                self.invalidate_input_cards_for_turn_end();

                // `!cmd` output is raw terminal bytes; strip escapes/controls
                // before it enters the transcript (bd-p45xh).
                let display = match super::tool_render::sanitize_terminal_text(&display) {
                    std::borrow::Cow::Borrowed(_) => display,
                    std::borrow::Cow::Owned(clean) => clean,
                };
                self.messages.push(ConversationMessage {
                    role: MessageRole::System,
                    content: display,
                    thinking: None,
                    collapsed: false,
                });
                self.scroll_to_bottom();
                self.input.focus();

                if !self.pending_inputs.is_empty() {
                    return Some(Cmd::new(|| Message::new(PiMsg::RunPending)));
                }
            }
            PiMsg::OAuthDeviceFlowStarted {
                attempt_id: _,
                provider,
                device_code,
                user_code,
                verification_uri,
                expires_in,
            } => {
                if self.pending_oauth.is_some() {
                    return None;
                }
                let message = format!(
                    "OAuth login: {provider}\n\n\
Open this URL:\n{verification_uri}\n\n\
If prompted, enter this code: {user_code}\n\
Code expires in {expires_in} seconds.\n\n\
After approving access in the browser, press Enter in Pi to complete login."
                );
                self.messages.push(ConversationMessage {
                    role: MessageRole::System,
                    content: message,
                    thinking: None,
                    collapsed: false,
                });
                self.scroll_to_bottom();
                self.pending_oauth = Some(PendingOAuth {
                    provider,
                    kind: PendingLoginKind::DeviceFlow,
                    verifier: String::new(),
                    oauth_config: None,
                    device_code: Some(device_code),
                    redirect_uri: None,
                });
                self.input_mode = InputMode::SingleLine;
                self.set_input_height(3);
                self.input.focus();
                self.status_message = None;
                self.agent_state = AgentState::Idle;
            }
            PiMsg::LoginFinished {
                attempt_id: _,
                error,
                retry,
            } => {
                if retry
                    && error.is_some()
                    && self
                        .pending_oauth
                        .as_ref()
                        .is_some_and(|pending| pending.kind == PendingLoginKind::DeviceFlow)
                {
                    if let Some(attempt) = self.login_attempt.as_mut() {
                        attempt.submitting = false;
                    }
                    self.agent_state = AgentState::Idle;
                    self.status_message = error;
                    self.input.focus();
                    return None;
                }
                let completed = self.pending_oauth.clone();
                let auth_path = self
                    .login_attempt
                    .as_ref()
                    .map_or_else(Config::auth_path, |attempt| attempt.auth_path.clone());
                self.retire_login();
                let mut changed_provider = None;
                let status = match (error, completed) {
                    (Some(error), _) => format!("Login failed: {error}"),
                    (None, Some(pending)) => {
                        changed_provider = Some(pending.provider.clone());
                        super::login_flow::success_status(&pending.provider, pending.kind)
                    }
                    (None, None) => return None,
                };
                self.status_message = Some(status.clone());
                self.messages.push(ConversationMessage::new(
                    MessageRole::System,
                    status.clone(),
                    None,
                ));
                self.scroll_to_bottom();
                if let Some(provider) = changed_provider {
                    return self.schedule_credential_sync(provider, auth_path, status);
                }
                if !self.pending_inputs.is_empty() {
                    return Some(Cmd::new(|| Message::new(PiMsg::RunPending)));
                }
            }
            PiMsg::RetryCommitted {
                session_id,
                messages,
                usage,
                text,
                status,
            } => {
                return self.handle_pi_message_with_session_retry(
                    PiMsg::RetryContentCommitted {
                        session_id,
                        messages,
                        usage,
                        content: UserContent::Text(text),
                        status,
                    },
                    attempts_remaining,
                );
            }
            PiMsg::RetryContentCommitted {
                session_id,
                messages,
                usage,
                content,
                status,
            } => {
                match self.session_event_ownership(&session_id) {
                    SessionEventOwnership::Current => {}
                    SessionEventOwnership::Stale => return None,
                    SessionEventOwnership::Busy => {
                        return self.retry_busy_session_event(
                            PiMsg::RetryContentCommitted {
                                session_id,
                                messages,
                                usage,
                                content,
                                status,
                            },
                            attempts_remaining,
                        );
                    }
                }
                self.apply_confirmed_conversation_reset(session_id, messages, usage, status);
                let retry_input = match content {
                    UserContent::Text(text) => PendingInput::GeneratedText(text),
                    UserContent::Blocks(blocks) => PendingInput::RetryBlocks(blocks),
                };
                if self.pending_inputs_paused_by_time_cap
                    || self.pending_inputs_paused_by_model_selection
                    || self.pending_inputs_paused_by_plan_control
                {
                    // A committed /retry owns the next foreground budget;
                    // earlier unclaimed work stays queued behind that target.
                    self.pending_inputs.push_front(retry_input);
                } else {
                    self.pending_inputs.push_back(retry_input);
                }
                self.pending_inputs_paused_by_time_cap = false;
                self.pending_inputs_paused_by_model_selection = false;
                self.pending_inputs_paused_by_plan_control = false;
                return self.run_next_pending();
            }
            PiMsg::ConversationReset {
                session_id,
                messages,
                usage,
                status,
            } => {
                match self.session_event_ownership(&session_id) {
                    SessionEventOwnership::Current => {}
                    SessionEventOwnership::Stale => {
                        if handoff_completion.is_some() {
                            self.finish_handoff_ui();
                            self.status_message = Some("Handoff finished for an earlier session; the current display was kept".to_string());
                        }
                        return None;
                    }
                    SessionEventOwnership::Busy => {
                        let event = PiMsg::ConversationReset {
                            session_id,
                            messages,
                            usage,
                            status,
                        };
                        if let Some(request_id) = handoff_completion {
                            if attempts_remaining == 0 {
                                self.finish_handoff_ui();
                                self.status_message = Some("Handoff saved; the busy session prevented a conversation display refresh".to_string());
                                return None;
                            }
                            return self.retry_busy_session_event(
                                PiMsg::HandoffFinished {
                                    request_id,
                                    event: Box::new(event),
                                },
                                attempts_remaining,
                            );
                        }
                        return self.retry_busy_session_event(event, attempts_remaining);
                    }
                }
                if handoff_completion.is_some() {
                    self.finish_handoff_ui();
                }
                self.apply_confirmed_conversation_reset(session_id, messages, usage, status);
            }
            PiMsg::SetEditorText {
                owner_session_id,
                text,
            } => {
                match self.session_event_ownership(&owner_session_id) {
                    SessionEventOwnership::Current => {}
                    SessionEventOwnership::Stale => return None,
                    SessionEventOwnership::Busy => {
                        return self.retry_busy_session_event(
                            PiMsg::SetEditorText {
                                owner_session_id,
                                text,
                            },
                            attempts_remaining,
                        );
                    }
                }
                self.park_fork_draft();
                self.input.set_value(&text);
                self.input.focus();
            }
            PiMsg::ForkInputReady => {}
            PiMsg::RestoreForkInput {
                owner_session_id,
                branch_anchor,
                text,
                content,
            } => {
                if let Err(error) =
                    crate::agent::AgentSession::validate_user_content_blocks(&content)
                {
                    self.status_message = Some(error.to_string());
                    return None;
                }
                self.parked_fork_drafts.push_back(ForkDraft {
                    owner_session_id,
                    branch_anchor,
                    text,
                    content,
                });
                self.status_message = Some(
                    "Forked input is retained. Send or clear the current draft to review it."
                        .to_string(),
                );
            }
            PiMsg::RestorePendingInput {
                owner_session_id,
                text,
            } => {
                match self.session_event_ownership(&owner_session_id) {
                    SessionEventOwnership::Current => {}
                    SessionEventOwnership::Stale => return None,
                    SessionEventOwnership::Busy => {
                        return self.retry_busy_session_event(
                            PiMsg::RestorePendingInput {
                                owner_session_id,
                                text,
                            },
                            attempts_remaining,
                        );
                    }
                }
                let combined = [text, self.input.value()]
                    .into_iter()
                    .filter(|value| !value.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                self.input.set_value(&combined);
                if combined.contains('\n') {
                    self.input_mode = InputMode::MultiLine;
                    self.set_input_height(6);
                }
                self.input.focus();
            }
            PiMsg::OpenTree {
                owner_session_id,
                initial_selected_id,
                label,
            } => {
                if self.agent_state != AgentState::Idle {
                    self.status_message = Some("Cannot open tree while processing".to_string());
                    return None;
                }

                let session = Arc::clone(&self.session);
                let Ok(session_guard) = session.try_lock() else {
                    return self.retry_busy_session_event(
                        PiMsg::OpenTree {
                            owner_session_id,
                            initial_selected_id,
                            label,
                        },
                        attempts_remaining,
                    );
                };
                if session_guard.header.id != owner_session_id {
                    return None;
                }
                let selector = TreeSelectorState::new(
                    &session_guard,
                    self.term_height,
                    initial_selected_id.as_deref(),
                    label,
                );
                self.tree_ui = Some(TreeUiState::Selector(selector));
            }
            PiMsg::ResourcesReloaded {
                resources,
                status,
                diagnostics,
            } => {
                let mut autocomplete_catalog = AutocompleteCatalog::from_resources(&resources);
                if let Some(manager) = &self.extensions {
                    autocomplete_catalog.extension_commands =
                        extension_commands_for_catalog(manager);
                }
                self.autocomplete.provider.set_catalog(autocomplete_catalog);
                self.autocomplete.close();
                self.resources = resources;
                self.apply_theme(Theme::resolve(&self.config, &self.cwd));
                self.agent_state = AgentState::Idle;
                self.current_tool = None;
                self.current_tool_id = None;
                self.current_tool_summary.clear();
                self.abort_handle = None;
                self.status_message = Some(status);
                if let Some(message) = diagnostics {
                    self.messages.push(ConversationMessage {
                        role: MessageRole::System,
                        content: message,
                        thinking: None,
                        collapsed: false,
                    });
                    self.scroll_to_bottom();
                }
                self.input.focus();
            }
            PiMsg::ExtensionUiRequest(request) => {
                return self.handle_extension_ui_request(request);
            }
            PiMsg::CapabilityPromptTick {
                id,
                generation,
                timer_generation,
            } => {
                return self.handle_capability_prompt_tick(&id, generation, timer_generation);
            }
            PiMsg::ExtensionCommandDone {
                command: _,
                display,
                is_error: _,
            } => {
                self.agent_state = AgentState::Idle;
                self.current_tool = None;

                // Extension command output is arbitrary text; strip
                // escapes/controls before it enters the transcript
                // (bd-p45xh, same class as tool and !cmd output).
                let display = match super::tool_render::sanitize_terminal_text(&display) {
                    std::borrow::Cow::Borrowed(_) => display,
                    std::borrow::Cow::Owned(clean) => clean,
                };
                self.messages.push(ConversationMessage {
                    role: MessageRole::System,
                    content: display,
                    thinking: None,
                    collapsed: false,
                });
                self.extension_custom_active = false;
                self.extension_custom_key_queue.clear();
                self.extension_custom_overlay = None;
                self.scroll_to_bottom();
                self.input.focus();

                if !self.pending_inputs.is_empty() {
                    return Some(Cmd::new(|| Message::new(PiMsg::RunPending)));
                }
            }
            PiMsg::OAuthCallbackPoll { attempt_id } => {
                let Some(attempt) = self.login_attempt.as_mut() else {
                    return None;
                };
                let Some(server) = attempt.callback.as_ref() else {
                    return None;
                };
                match server.rx.try_recv() {
                    Ok(path) => {
                        let callback_url = format!("http://localhost:{}{path}", server.port);
                        return self.handle_pi_message(PiMsg::OAuthCallbackReceived {
                            attempt_id,
                            callback_url,
                        });
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        return Some(Self::login_callback_poll_cmd(attempt_id));
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        attempt.callback = None;
                        self.status_message = Some(
                            "Callback listener stopped; paste the authorization code to continue"
                                .to_string(),
                        );
                    }
                }
            }
            PiMsg::OAuthCallbackReceived {
                attempt_id: _,
                callback_url,
            } => {
                // Browser input is never valid for an API-key or device prompt.
                if let Some(pending) = self.pending_oauth.clone().filter(|pending| {
                    pending.kind == PendingLoginKind::OAuth
                        && self
                            .login_attempt
                            .as_ref()
                            .is_some_and(|attempt| !attempt.submitting)
                }) {
                    self.messages.push(ConversationMessage {
                        role: MessageRole::System,
                        content: "Authorization callback received from browser.".to_string(),
                        thinking: None,
                        collapsed: false,
                    });
                    self.scroll_to_bottom();
                    return self.submit_oauth_code(&callback_url, pending);
                }
            }
        }
        None
    }

    fn handle_extension_ui_request(&mut self, request: ExtensionUiRequest) -> Option<Cmd> {
        // Capability-specific prompts get a dedicated modal overlay fed by
        // an ordered, generation-bound queue so a second concurrent request
        // can no longer overwrite (and orphan) the first (bd-yllbn).
        if CapabilityPromptOverlay::is_capability_prompt(&request) {
            return self.enqueue_capability_prompt(CapabilityPromptOverlay::from_request(request));
        }
        match request.method.as_str() {
            "getEditorText" | "get_editor_text" => {
                let value = Value::String(self.input.value());
                self.send_extension_ui_response(ExtensionUiResponse {
                    id: request.id,
                    value: Some(value),
                    cancelled: false,
                });
                return None;
            }
            "getAllThemes" | "get_all_themes" => {
                let value = Value::Array(self.collect_extension_theme_infos());
                self.send_extension_ui_response(ExtensionUiResponse {
                    id: request.id,
                    value: Some(value),
                    cancelled: false,
                });
                return None;
            }
            "getTheme" | "get_theme" => {
                let name = request
                    .payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let value = if name.is_empty() {
                    Value::Null
                } else {
                    Theme::resolve_spec(&name, &self.cwd)
                        .ok()
                        .and_then(|theme| serde_json::to_value(theme).ok())
                        .unwrap_or(Value::Null)
                };
                self.send_extension_ui_response(ExtensionUiResponse {
                    id: request.id,
                    value: Some(value),
                    cancelled: false,
                });
                return None;
            }
            "setTheme" | "set_theme" => {
                let name = request
                    .payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mut response = serde_json::Map::new();
                if name.is_empty() {
                    response.insert("success".to_string(), Value::Bool(false));
                    response.insert(
                        "error".to_string(),
                        Value::String("Theme name is required".to_string()),
                    );
                } else {
                    match Theme::resolve_spec(&name, &self.cwd) {
                        Ok(theme) => {
                            let theme_name = theme.name.clone();
                            self.apply_theme(theme);
                            self.config.theme = Some(theme_name);
                            response.insert("success".to_string(), Value::Bool(true));
                        }
                        Err(err) => {
                            response.insert("success".to_string(), Value::Bool(false));
                            response.insert("error".to_string(), Value::String(err.to_string()));
                        }
                    }
                }
                self.send_extension_ui_response(ExtensionUiResponse {
                    id: request.id,
                    value: Some(Value::Object(response)),
                    cancelled: false,
                });
                return None;
            }
            _ => {}
        }
        if request.method == "custom" {
            self.handle_custom_extension_ui_request(request);
            return None;
        }
        if request.expects_response() {
            self.input_card_order.push_back(InputCardKind::Extension);
            self.extension_ui_queue.push_back(request);
            self.advance_extension_ui_queue();
        } else {
            self.apply_extension_ui_effect(&request);
        }
        None
    }

    /// Invalidate every live or queued input card bound to the finished turn
    /// BEFORE idle handling hands control back (bd-1qol9): asks respond as
    /// dismissed and extension prompts receive cancelled responses so their
    /// senders fail fast instead of leaking past the turn. QUEUED items are
    /// drained first so resolution side effects cannot resurrect card
    /// activations behind this sweep's back.
    pub(super) fn invalidate_input_cards_for_turn_end(&mut self) {
        let _ = std::mem::take(&mut self.input_card_order);

        while let Some(request) = self.ask_ui_queue.pop_front() {
            if let Some(tool) = &self.ask_tool {
                let _ = tool.respond_ui(
                    &request.id,
                    crate::ask::AskResponse {
                        answers: Vec::new(),
                        dismissed: true,
                    },
                );
            }
        }

        while let Some(request) = self.extension_ui_queue.pop_front() {
            self.send_extension_ui_response_quiet(ExtensionUiResponse {
                id: request.id,
                value: None,
                cancelled: true,
            });
        }

        if let Some(card) = self.active_ask_ui.take() {
            self.finish_ask_ui(&card, true);
        }
        if let Some(active) = self.active_extension_ui.take() {
            self.active_extension_ui_navigation = None;
            self.send_extension_ui_response_quiet(ExtensionUiResponse {
                id: active.id,
                value: None,
                cancelled: true,
            });
            self.complete_input_card_transition(InputCardKind::Extension);
        }

        self.active_input_card_kind = None;
        self.restore_card_draft_after_cards_settle();
        self.drain_capability_prompts_for_session_reset();
    }

    /// FIFO capacity for queued capability prompts (bd-yllbn).
    const MAX_CAPABILITY_PROMPT_QUEUE: usize = 8;

    const fn next_capability_prompt_generation(&mut self) -> u64 {
        self.capability_prompt_generation += 1;
        self.capability_prompt_generation
    }

    /// Enqueue an incoming capability prompt or activate it immediately.
    ///
    /// Arrival order is preserved exactly; a prompt arriving beyond the
    /// bound is denied fail-closed immediately so every request receives
    /// exactly one terminal response and no extension can strand on the
    /// TUI bridge waiting for a decision that was silently discarded.
    ///
    /// A QUEUED prompt also schedules its OWN expiry wake (bd-yllbn reopen
    /// audit): its bounded lifetime must not depend on the active overlay
    /// resolving first, otherwise an unbudgeted embedder-sourced prompt can
    /// strand bounded successors past their deadlines indefinitely.
    fn enqueue_capability_prompt(&mut self, mut overlay: CapabilityPromptOverlay) -> Option<Cmd> {
        overlay.generation = self.next_capability_prompt_generation();
        if overlay
            .expires_at
            .is_some_and(|deadline| deadline <= std::time::Instant::now())
        {
            overlay.cancel_timer();
            self.send_extension_ui_response_quiet(overlay.request.auto_deny_response());
            return None;
        }
        if self.capability_prompt.is_none() {
            return self.activate_capability_prompt(overlay);
        }
        if self.capability_prompt_queue.len() >= Self::MAX_CAPABILITY_PROMPT_QUEUE {
            let response = ExtensionUiResponse {
                id: overlay.request.id,
                value: Some(Value::Bool(false)),
                cancelled: true,
            };
            self.send_extension_ui_response_quiet(response);
            return None;
        }
        let queue_wake = Self::capability_prompt_queue_deadline_cmd(&overlay);
        self.capability_prompt_queue.push_back(overlay);
        queue_wake
    }

    /// Promote an overlay to the active slot and schedule its first redraw.
    fn activate_capability_prompt(&mut self, mut overlay: CapabilityPromptOverlay) -> Option<Cmd> {
        // Replace any queued deadline waiter. A queued wake already in the
        // program mailbox carries the previous timer epoch and is ignored.
        overlay.restart_timer();
        let tick_cmd = Self::capability_prompt_tick_cmd(&overlay);
        self.capability_prompt = Some(overlay);
        tick_cmd
    }

    /// Cancellable periodic wake for one exact prompt generation.
    ///
    /// Each wait is at most one second, causing an idle TUI repaint so the
    /// displayed countdown visibly decreases. The overlay-owned cancellation
    /// signal interrupts the wait immediately on resolution/reset/quit, while
    /// `(id, generation, timer_generation)` makes already-enqueued stale
    /// ticks harmless.
    fn capability_prompt_tick_cmd(overlay: &CapabilityPromptOverlay) -> Option<Cmd> {
        let expires_at = overlay.expires_at?;
        let id = overlay.request.id.clone();
        let generation = overlay.generation;
        let timer_generation = overlay.timer_generation();
        let remaining = expires_at.saturating_duration_since(std::time::Instant::now());
        let delay = remaining.min(std::time::Duration::from_secs(1));
        let timer = overlay.timer();
        Some(Cmd::new_optional(move || {
            timer.wait(delay).then(|| {
                Message::new(PiMsg::CapabilityPromptTick {
                    id,
                    generation,
                    timer_generation,
                })
            })
        }))
    }

    /// Queued prompts do not need repaint ticks. Wait directly for their own
    /// absolute deadline; promotion cancels and replaces this command.
    fn capability_prompt_queue_deadline_cmd(overlay: &CapabilityPromptOverlay) -> Option<Cmd> {
        let expires_at = overlay.expires_at?;
        let id = overlay.request.id.clone();
        let generation = overlay.generation;
        let timer_generation = overlay.timer_generation();
        let remaining = expires_at.saturating_duration_since(std::time::Instant::now());
        let timer = overlay.timer();
        Some(Cmd::new_optional(move || {
            timer.wait(remaining).then(|| {
                Message::new(PiMsg::CapabilityPromptTick {
                    id,
                    generation,
                    timer_generation,
                })
            })
        }))
    }

    /// Pop the next queued prompt into the active slot (bd-yllbn).
    ///
    /// `pub(super)`: shared with `keybindings`, which promotes the FIFO
    /// successor whenever the user manually resolves the active prompt.
    pub(super) fn activate_next_capability_prompt(&mut self) -> Option<Cmd> {
        loop {
            let next = self.capability_prompt_queue.pop_front()?;
            if self.capability_prompt_is_live(&next.request.id) {
                return self.activate_capability_prompt(next);
            }
            // Its hostcall was cancelled or timed out while it waited; nobody
            // is left to answer, so it must not occupy the active slot.
            next.cancel_timer();
        }
    }

    /// Whether the manager still awaits an answer for this prompt. A hostcall
    /// cancelled or timed out on the extension side releases its pending
    /// entry without telling the TUI, so a displayed prompt can outlive it.
    fn capability_prompt_is_live(&self, id: &str) -> bool {
        self.extensions
            .as_ref()
            .is_none_or(|manager| manager.ui_request_is_pending(id))
    }

    /// Auto-deny path for an elapsed capability-prompt deadline (bd-yllbn).
    ///
    /// Two independent resolution targets carry the exact request, prompt,
    /// and timer generation so stale, late, or foreign wakes can never
    /// dismiss, answer, or rearm a different prompt:
    ///
    /// 1. the ACTIVE overlay — denied, then the FIFO successor promotes;
    /// 2. any QUEUED prompt whose own deadline passed while it waits behind
    ///    the active slot — removed and denied WITHOUT touching or promoting
    ///    anything else. This keeps every bounded successor honest even when
    ///    the currently displayed prompt carries no timeout of its own
    ///    (bd-yllbn reopen audit).
    fn handle_capability_prompt_tick(
        &mut self,
        id: &str,
        generation: u64,
        timer_generation: u64,
    ) -> Option<Cmd> {
        let now = std::time::Instant::now();
        let matches_active = self.capability_prompt.as_ref().is_some_and(|prompt| {
            prompt.request.id == id
                && prompt.generation == generation
                && prompt.timer_generation() == timer_generation
        });
        if !matches_active {
            let queue_index = self.capability_prompt_queue.iter().position(|prompt| {
                prompt.request.id == id
                    && prompt.generation == generation
                    && prompt.timer_generation() == timer_generation
            });
            let queue_index = queue_index?;
            if !self.capability_prompt_is_live(id) {
                if let Some(orphan) = self.capability_prompt_queue.remove(queue_index) {
                    orphan.cancel_timer();
                }
                return None;
            }
            let queued = self.capability_prompt_queue.get(queue_index)?;
            if queued.has_time_remaining(now) {
                let queued = self.capability_prompt_queue.get_mut(queue_index)?;
                // Invalidate this delivered epoch before arming its
                // replacement. A duplicate copy of the current tick can then
                // never create a second live waiter chain.
                queued.restart_timer();
                return Self::capability_prompt_queue_deadline_cmd(queued);
            }
            // Ids are unique per request and generations are monotonic, so at
            // most one queued item can carry this identity.
            if let Some(expired) = self.capability_prompt_queue.remove(queue_index) {
                expired.cancel_timer();
                let response = expired.request.auto_deny_response();
                self.send_extension_ui_response_quiet(response);
            }
            return None;
        }
        if !self.capability_prompt_is_live(id) {
            // The periodic repaint doubles as the liveness probe: an orphaned
            // overlay is dismissed unanswered and the queue moves on.
            if let Some(orphan) = self.capability_prompt.take() {
                orphan.cancel_timer();
            }
            return self.activate_next_capability_prompt();
        }
        if self
            .capability_prompt
            .as_ref()
            .is_some_and(|prompt| prompt.has_time_remaining(now))
        {
            let active = self.capability_prompt.as_mut()?;
            // Every scheduled waiter owns a fresh epoch. Replaying the tick
            // that led here is therefore inert instead of forking another
            // periodic repaint chain.
            active.restart_timer();
            return Self::capability_prompt_tick_cmd(active);
        }
        let expired = self.capability_prompt.take()?;
        expired.cancel_timer();
        let response = expired.request.auto_deny_response();
        self.send_extension_ui_response_quiet(response);
        self.activate_next_capability_prompt()
    }

    /// Session transitions (compaction/fork/reset) drop prompts wholesale:
    /// each is answered cancelled so manager pending entries clear promptly
    /// and hostcalls fail closed. Dropped prompts are never answered allow
    /// and persistent permission state is untouched (bd-yllbn).
    pub(super) fn drain_capability_prompts_for_session_reset(&mut self) {
        let mut dropped = std::mem::take(&mut self.capability_prompt_queue);
        if let Some(active) = self.capability_prompt.take() {
            dropped.push_front(active);
        }
        for prompt in dropped {
            prompt.cancel_timer();
            let response = ExtensionUiResponse {
                id: prompt.request.id,
                value: Some(Value::Bool(false)),
                cancelled: true,
            };
            self.send_extension_ui_response_quiet(response);
        }
    }

    /// Respond without the user-visible "no pending request" status noise;
    /// used by timer/drain paths racing the manager's own timeout sweep.
    fn send_extension_ui_response_quiet(&self, response: ExtensionUiResponse) {
        if let Some(manager) = &self.extensions {
            let _ = manager.respond_ui(response);
        }
    }

    fn collect_extension_theme_infos(&self) -> Vec<Value> {
        let mut entries: Vec<(String, Option<String>)> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        let mut push_entry = |name: &str, path: Option<String>| {
            let key = name.to_ascii_lowercase();
            if seen.insert(key) {
                entries.push((name.to_string(), path));
            }
        };

        push_entry("dark", None);
        push_entry("light", None);
        push_entry("solarized", None);

        for path in Theme::discover_themes(&self.cwd) {
            if let Ok(theme) = Theme::load(&path) {
                push_entry(&theme.name, Some(path.display().to_string()));
            }
        }

        entries.sort_by_key(|entry| entry.0.to_ascii_lowercase());

        entries
            .into_iter()
            .map(|(name, path)| {
                let mut map = serde_json::Map::new();
                map.insert("name".to_string(), Value::String(name));
                map.insert("path".to_string(), path.map_or(Value::Null, Value::String));
                Value::Object(map)
            })
            .collect()
    }

    fn handle_custom_extension_ui_request(&mut self, request: ExtensionUiRequest) {
        let mode = request
            .payload
            .get("mode")
            .or_else(|| request.payload.get("phase"))
            .and_then(Value::as_str)
            .unwrap_or("poll");
        let closing = mode.eq_ignore_ascii_case("close")
            || request
                .payload
                .get("close")
                .and_then(Value::as_bool)
                .unwrap_or(false);

        if closing {
            self.extension_custom_active = false;
            self.extension_custom_overlay = None;
            self.extension_custom_key_queue.clear();
        } else {
            self.extension_custom_active = true;
            if self.extension_custom_overlay.is_none() {
                self.extension_custom_overlay = Some(ExtensionCustomOverlay::default());
            }
            if let Some(overlay) = self.extension_custom_overlay.as_mut() {
                if request.extension_id.is_some() {
                    overlay.extension_id.clone_from(&request.extension_id);
                }
                if let Some(title) = request.payload.get("title") {
                    overlay.title = title.as_str().map(std::string::ToString::to_string);
                }
            }
        }

        let mut response = serde_json::Map::new();
        let width = self.custom_overlay_width_from_payload(&request.payload);
        response.insert(
            "width".to_string(),
            Value::from(u64::try_from(width).unwrap_or(80)),
        );
        if let Some(key) = self.extension_custom_key_queue.pop_front() {
            response.insert("key".to_string(), Value::String(key));
        }
        if !self.extension_custom_active {
            response.insert("closed".to_string(), Value::Bool(true));
        }

        self.send_extension_ui_response(ExtensionUiResponse {
            id: request.id,
            value: Some(Value::Object(response)),
            cancelled: false,
        });
    }

    fn custom_overlay_width_from_payload(&self, payload: &Value) -> usize {
        fn parse_percent_basis_points(raw: &str) -> Option<u32> {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }

            let mut parts = trimmed.split('.');
            let whole_part = parts.next()?;
            let frac_part = parts.next();
            if parts.next().is_some() || whole_part.is_empty() {
                return None;
            }
            if !whole_part.chars().all(|ch| ch.is_ascii_digit()) {
                return None;
            }

            let whole = whole_part.parse::<u32>().ok()?;
            let mut basis_points = whole.checked_mul(100)?;

            if let Some(frac_part) = frac_part {
                if !frac_part.chars().all(|ch| ch.is_ascii_digit()) {
                    return None;
                }
                let mut digits = frac_part.chars();
                let first = digits.next().and_then(|ch| ch.to_digit(10)).unwrap_or(0);
                let second = digits.next().and_then(|ch| ch.to_digit(10)).unwrap_or(0);
                let third = digits.next().and_then(|ch| ch.to_digit(10)).unwrap_or(0);

                let mut fractional = first * 10 + second;
                if third >= 5 {
                    fractional = fractional.saturating_add(1);
                }
                basis_points = basis_points.checked_add(fractional)?;
            }

            Some(basis_points)
        }

        fn parse_width_spec(spec: &Value, base: usize) -> Option<usize> {
            match spec {
                Value::Number(num) => num
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n > 0),
                Value::String(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    if let Some(percent) = trimmed.strip_suffix('%') {
                        let basis_points = parse_percent_basis_points(percent)?;
                        if basis_points == 0 {
                            return None;
                        }
                        let base = u128::try_from(base).ok()?;
                        let width = base
                            .checked_mul(u128::from(basis_points))?
                            .checked_add(5_000)?
                            / 10_000;
                        let width = usize::try_from(width).ok()?;
                        return Some(width.max(1));
                    }
                    trimmed.parse::<usize>().ok().filter(|n| *n > 0)
                }
                _ => None,
            }
        }

        let base = self
            .term_width
            .saturating_sub(4)
            .max(EXTENSION_CUSTOM_MIN_WIDTH);
        let spec = payload
            .pointer("/overlayOptions/width")
            .or_else(|| payload.get("width"));
        spec.and_then(|value| parse_width_spec(value, base))
            .unwrap_or(base)
            .max(EXTENSION_CUSTOM_MIN_WIDTH)
    }

    fn apply_extension_ui_effect(&mut self, request: &ExtensionUiRequest) {
        match request.method.as_str() {
            "notify" => self.apply_extension_notify_effect(request),
            "setStatus" | "set_status" => self.apply_extension_status_effect(request),
            "setWidget" | "set_widget" => self.apply_extension_widget_effect(request),
            "setTitle" | "set_title" => self.apply_extension_title_effect(request),
            "set_editor_text" => self.apply_extension_editor_text_effect(request),
            // An op this stack does not know is dropped without a word, so
            // `extensions_js.rs` declaring a `pi.ui(...)` call proves nothing
            // on its own — the bridge is happy either way. Anything added
            // there needs an arm here (or, for ops that answer the caller, in
            // `handle_extension_ui_request`) before it does anything.
            _ => {}
        }
    }

    fn apply_extension_notify_effect(&mut self, request: &ExtensionUiRequest) {
        let title = request
            .payload
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Notification");
        let message = request
            .payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("");
        let level = request
            .payload
            .get("level")
            .and_then(Value::as_str)
            .or_else(|| request.payload.get("notifyType").and_then(Value::as_str))
            .or_else(|| request.payload.get("notify_type").and_then(Value::as_str))
            .unwrap_or("info");
        self.messages.push(ConversationMessage {
            role: MessageRole::System,
            content: format!("Extension notify ({level}): {title} {message}"),
            thinking: None,
            collapsed: false,
        });
        self.scroll_to_bottom();
    }

    fn apply_extension_status_effect(&mut self, request: &ExtensionUiRequest) {
        let status_text = request
            .payload
            .get("statusText")
            .and_then(Value::as_str)
            .or_else(|| request.payload.get("status_text").and_then(Value::as_str))
            .or_else(|| request.payload.get("text").and_then(Value::as_str))
            .unwrap_or("");
        if status_text.is_empty() {
            return;
        }

        let status_key = request
            .payload
            .get("statusKey")
            .and_then(Value::as_str)
            .or_else(|| request.payload.get("status_key").and_then(Value::as_str))
            .unwrap_or("");

        self.status_message = Some(if status_key.is_empty() {
            status_text.to_string()
        } else {
            format!("{status_key}: {status_text}")
        });
    }

    fn apply_extension_widget_effect(&mut self, request: &ExtensionUiRequest) {
        let widget_key = request
            .payload
            .get("widgetKey")
            .and_then(Value::as_str)
            .or_else(|| request.payload.get("widget_key").and_then(Value::as_str))
            .unwrap_or("widget");

        let lines = request
            .payload
            .get("widgetLines")
            .or_else(|| request.payload.get("widget_lines"))
            .or_else(|| request.payload.get("lines"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        if widget_key == EXTENSION_CUSTOM_WIDGET_KEY {
            self.apply_custom_overlay_widget_effect(request, lines);
            return;
        }

        let content = request
            .payload
            .get("content")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or_else(|| (!lines.is_empty()).then(|| lines.join("\n")));

        if let Some(content) = content {
            self.messages.push(ConversationMessage {
                role: MessageRole::System,
                content: format!("Extension widget ({widget_key}):\n{content}"),
                thinking: None,
                collapsed: false,
            });
            self.scroll_to_bottom();
        }
    }

    fn apply_custom_overlay_widget_effect(
        &mut self,
        request: &ExtensionUiRequest,
        lines: Vec<String>,
    ) {
        let should_clear = request
            .payload
            .get("clear")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if should_clear {
            self.extension_custom_overlay = None;
            self.extension_custom_active = false;
            self.extension_custom_key_queue.clear();
            return;
        }

        self.extension_custom_active = true;
        if self.extension_custom_overlay.is_none() {
            self.extension_custom_overlay = Some(ExtensionCustomOverlay::default());
        }
        if let Some(overlay) = self.extension_custom_overlay.as_mut() {
            if request.extension_id.is_some() {
                overlay.extension_id.clone_from(&request.extension_id);
            }
            if let Some(title) = request.payload.get("title") {
                overlay.title = title.as_str().map(std::string::ToString::to_string);
            }
            overlay.lines = lines;
        }
    }

    fn apply_extension_title_effect(&mut self, request: &ExtensionUiRequest) {
        if let Some(title) = request.payload.get("title").and_then(Value::as_str) {
            self.status_message = Some(format!("Title: {title}"));
        }
    }

    fn apply_extension_editor_text_effect(&mut self, request: &ExtensionUiRequest) {
        if let Some(text) = request.payload.get("text").and_then(Value::as_str) {
            self.park_fork_draft();
            self.input.set_value(text);
        }
    }

    pub(super) fn send_extension_ui_response(&mut self, response: ExtensionUiResponse) {
        if let Some(manager) = &self.extensions {
            if !manager.respond_ui(response) {
                self.status_message = Some("No pending extension UI request".to_string());
            }
        } else {
            self.status_message = Some("Extensions are disabled".to_string());
        }
    }

    /// A cancelled provider/server wait releases only its own cards. Keep the
    /// mixed Ask/extension order aligned when removing buffered requests.
    pub(super) fn prune_expired_ask_cards(&mut self) -> bool {
        let Some(tool) = self.ask_tool.clone() else {
            return false;
        };
        let mut queued = VecDeque::new();
        self.ask_ui_queue.retain(|request| {
            let pending = tool.channel_ui_request_is_pending(&request.id);
            queued.push_back(pending);
            pending
        });
        let mut active = self.active_ask_ui.is_some();
        self.input_card_order.retain(|kind| {
            if *kind != InputCardKind::Ask {
                true
            } else if active {
                active = false;
                true
            } else {
                queued.pop_front().unwrap_or(false)
            }
        });
        let released = self
            .active_ask_ui
            .as_ref()
            .is_some_and(|card| !tool.channel_ui_request_is_pending(&card.request.id));
        if released {
            self.active_ask_ui = None;
            self.complete_input_card_transition(InputCardKind::Ask);
        }
        self.restore_card_draft_after_cards_settle();
        released
    }

    /// Ask cards (bd-cv653.3.8): show the next queued request's current
    /// question as a conversation card and focus the input for the reply.
    fn advance_ask_ui_queue(&mut self) {
        // bd-1qol9: cards are globally serialized — whichever kind is active
        // owns the editor until it resolves; nothing else may activate.
        if self.active_input_card_kind.is_some() {
            return;
        }
        let Some(request) = self.ask_ui_queue.pop_front() else {
            return;
        };
        self.capture_preexisting_card_draft();
        self.active_input_card_kind = Some(InputCardKind::Ask);
        self.active_ask_ui = Some(crate::interactive::ActiveAskCard {
            request,
            question_index: 0,
            answers: Vec::new(),
            selected: 0,
            checked: Vec::new(),
            message_index: 0,
        });
        self.show_active_ask_question();
    }

    fn show_active_ask_question(&mut self) {
        let Some(card) = &self.active_ask_ui else {
            return;
        };
        let questions = &card.request.request.questions;
        let Some(question) = questions.get(card.question_index) else {
            return;
        };
        let prompt =
            crate::ask::format_question_card(question, card.question_index, questions.len());
        let message_index = self.messages.len();
        self.messages.push(ConversationMessage {
            role: MessageRole::System,
            content: prompt,
            thinking: None,
            collapsed: false,
        });
        if let Some(card) = self.active_ask_ui.as_mut() {
            card.message_index = message_index;
        }
        self.refresh_active_ask_card();
        self.scroll_to_bottom();
        self.input.focus();
    }

    /// Update only the current ask message so arrow presses neither grow the
    /// transcript nor rewrite a later async agent message.
    pub(super) fn refresh_active_ask_card(&mut self) {
        let Some(card) = self.active_ask_ui.as_ref() else {
            return;
        };
        let Some(question) = card.request.request.questions.get(card.question_index) else {
            return;
        };
        let (text, _) = crate::ask::render_question_card(
            question,
            card.question_index,
            card.request.request.questions.len(),
            Some((card.selected, &card.checked)),
        );
        if let Some(message) = self.messages.get_mut(card.message_index) {
            message.content = text;
            // Streaming reuses the finalized-message prefix without checking
            // content hashes. In-place cursor and checkbox edits invalidate it.
            self.message_render_cache.invalidate_prefix();
        }
    }

    /// Handle one line of input for the active ask card. Returns `true`
    /// when the input was consumed by the card.
    pub(super) fn handle_ask_ui_input(&mut self, message: &str) -> bool {
        let Some(mut card) = self.active_ask_ui.take() else {
            return false;
        };
        let questions = &card.request.request.questions;
        let Some(question) = questions.get(card.question_index) else {
            // Defensive: malformed state — dismiss rather than wedge input.
            self.finish_ask_ui(&card, true);
            return true;
        };
        match crate::ask::parse_question_reply(question, message) {
            Err(error) => {
                self.status_message = Some(error);
                self.active_ask_ui = Some(card);
            }
            Ok(crate::ask::QuestionReply::Cancel) => {
                self.finish_ask_ui(&card, true);
            }
            Ok(reply) => {
                let (selected, other) = match reply {
                    crate::ask::QuestionReply::Selected(selected) => (selected, None),
                    crate::ask::QuestionReply::Other(other) => (Vec::new(), Some(other)),
                    crate::ask::QuestionReply::Cancel => unreachable!("handled above"),
                };
                card.answers.push(crate::ask::AskAnswer {
                    question_id: crate::ask::effective_question_id(question, card.question_index),
                    selected,
                    other,
                });
                let next = card.question_index + 1;
                if next < card.request.request.questions.len() {
                    // The previous answer belongs to the resolved question,
                    // never to the successor editor state.
                    card.question_index = next;
                    card.selected = 0;
                    card.checked.clear();
                    self.input.reset();
                    self.input.focus();
                    self.active_ask_ui = Some(card);
                    self.show_active_ask_question();
                } else {
                    self.finish_ask_ui(&card, false);
                }
            }
        }
        true
    }

    /// Whether a pending ask or extension UI card currently owns the input
    /// line. Cards arrive mid-turn, so callers must check this before any
    /// "agent is busy" gating of the editor.
    pub(super) const fn has_pending_input_card(&self) -> bool {
        self.active_ask_ui.is_some() || self.active_extension_ui.is_some()
    }

    /// Route the editor content to the pending ask/extension card, if any.
    /// Returns `None` when no card is pending (the caller continues with its
    /// normal submit/queue handling); otherwise the card consumed the line.
    /// An empty editor is a no-op so Enter cannot accidentally answer.
    // Outer None = "no card pending, caller keeps its normal submit path";
    // inner Option is the routed command itself. Flattening would lose the
    // pending/not-pending distinction.
    #[allow(clippy::option_option)]
    pub(super) fn submit_pending_card_answer(&mut self) -> Option<Option<Cmd>> {
        if !self.has_pending_input_card() {
            return None;
        }
        let value = self.input.value();
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Some(None);
        }
        Some(self.submit_message(trimmed))
    }

    /// Dismiss the active ask card (Escape). Returns `true` when a card was
    /// pending and has been resolved as dismissed.
    pub(super) fn dismiss_active_ask_ui(&mut self) -> bool {
        let Some(card) = self.active_ask_ui.take() else {
            return false;
        };
        self.finish_ask_ui(&card, true);
        true
    }

    fn finish_ask_ui(&mut self, card: &crate::interactive::ActiveAskCard, dismissed: bool) {
        let response = crate::ask::AskResponse {
            answers: if dismissed {
                Vec::new()
            } else {
                card.answers.clone()
            },
            dismissed,
        };
        let delivered = self.ask_tool.as_ref().map_or(Ok(false), |tool| {
            tool.respond_ui(&card.request.id, response)
        });
        match delivered {
            Ok(false) => {
                self.status_message = Some("Ask request expired before the answer".to_string());
            }
            Ok(true) if dismissed => {
                self.status_message = Some("Question dismissed".to_string());
            }
            Ok(true) => {}
            Err(error) => {
                // Invalid replies leave the waiter alive. Keep its editor
                // reachable so the user can correct the current answer.
                self.status_message = Some(error.to_string());
                let mut retry = card.clone();
                if !dismissed {
                    retry.answers.truncate(retry.question_index);
                }
                self.active_ask_ui = Some(retry);
                return;
            }
        }
        self.complete_input_card_transition(InputCardKind::Ask);
    }

    /// Redraw the focused extension row in place; the original host formatter
    /// remains authoritative for provenance and sanitization.
    pub(super) fn refresh_active_extension_card(&mut self) {
        let Some(request) = self.active_extension_ui.as_ref() else {
            return;
        };
        let Some(nav) = self.active_extension_ui_navigation.as_ref() else {
            return;
        };
        if request.id != nav.request_id {
            return;
        }
        let (content, _) =
            super::ext_session::render_extension_ui_prompt(request, Some(nav.selected));
        if let Some(message) = self.messages.get_mut(nav.message_index) {
            message.content = content;
            self.message_render_cache.invalidate_prefix();
        }
    }

    /// Resolve an ACTIVE extension text-card by parsing the editor line.
    /// Mirrors the ask-side bookkeeping (bd-1qol9).
    pub(super) fn resolve_active_extension_ui_with_line(&mut self, message: &str) -> bool {
        let Some(active) = self.active_extension_ui.take() else {
            return false;
        };
        match parse_extension_ui_response(&active, message) {
            Ok(response) => {
                self.active_extension_ui_navigation = None;
                self.send_extension_ui_response(response);
                self.complete_input_card_transition(InputCardKind::Extension);
            }
            Err(err) => {
                self.status_message = Some(err);
                self.active_extension_ui = Some(active);
            }
        }
        true
    }

    /// Pop the resolved kind off the global order ledger. Returns `true` when
    /// the head matched (caller should then try to activate the successor).
    fn resolve_order_head_after(&mut self, kind: InputCardKind) -> bool {
        if self.input_card_order.front() == Some(&kind) {
            self.input_card_order.pop_front();
            true
        } else {
            false
        }
    }

    /// Atomically relinquish the editor after a terminal card resolution.
    ///
    /// Consumed input must be cleared before a successor activates; otherwise
    /// its draft-capture step can mistake the previous card's answer for a
    /// pre-card user draft. This is also the single place that advances the
    /// global order ledger and restores the original draft once the burst is
    /// fully settled (bd-q66i1).
    fn complete_input_card_transition(&mut self, kind: InputCardKind) {
        self.input.reset();
        self.input.focus();
        if self.active_input_card_kind == Some(kind) {
            self.active_input_card_kind = None;
        }
        if self.resolve_order_head_after(kind) {
            self.try_activate_next_input_card_impl();
        } else {
            match kind {
                InputCardKind::Ask => self.advance_ask_ui_queue(),
                InputCardKind::Extension => self.advance_extension_ui_queue(),
            }
        }
        self.restore_card_draft_after_cards_settle();
    }

    /// Snapshot the user's in-progress draft exactly once per card burst
    /// (bd-1qol9). Subsequent arrivals and queue promotions never clobber an
    /// existing snapshot.
    fn capture_preexisting_card_draft(&mut self) {
        self.park_fork_draft();
        if self.card_draft_snapshot.is_none() && !self.input.value().trim().is_empty() {
            self.card_draft_snapshot = Some(self.input.value());
            // AC: first activation snapshots AND clears the preexisting draft
            // (bd-1qol9); the editor now belongs to the card.
            self.input.reset();
        }
    }

    /// Explicit merge policy: once the LAST card resolves, restore the
    /// captured draft only into an empty editor (the modal ownership model
    /// means anything typed meanwhile would have been consumed as answers).
    pub(super) fn restore_card_draft_after_cards_settle(&mut self) {
        if self.has_pending_input_card() || self.active_input_card_kind.is_some() {
            return;
        }
        if !self.ask_ui_queue.is_empty() || !self.extension_ui_queue.is_empty() {
            return;
        }
        if self.input.value().trim().is_empty()
            && let Some(draft) = self.card_draft_snapshot.take()
        {
            self.input.set_value(&draft);
        }
    }

    /// Generically dismiss whichever card currently owns the editor (Escape,
    /// bd-1qol9): ask cards resolve as dismissed; extension prompts receive
    /// a cancelled response. The provider turn is never aborted.
    pub(super) fn dismiss_active_input_card(&mut self) -> bool {
        match self.active_input_card_kind {
            Some(InputCardKind::Ask) => self.dismiss_active_ask_ui(),
            Some(InputCardKind::Extension) => {
                if let Some(active) = self.active_extension_ui.take() {
                    self.active_extension_ui_navigation = None;
                    self.send_extension_ui_response_quiet(ExtensionUiResponse {
                        id: active.id,
                        value: None,
                        cancelled: true,
                    });
                    self.complete_input_card_transition(InputCardKind::Extension);
                    true
                } else {
                    false
                }
            }
            None => false,
        }
    }

    /// Global activation stepper: promote the next queued card of ANY kind
    /// while its order head still stands, honoring mutual exclusion.
    pub(super) fn try_activate_next_input_card_impl(&mut self) {
        loop {
            if self.active_input_card_kind.is_some() {
                return;
            }
            let Some(head) = self.input_card_order.front().copied() else {
                return;
            };
            match head {
                InputCardKind::Ask => {
                    if self.ask_ui_queue.is_empty() {
                        self.input_card_order.pop_front();
                        continue;
                    }
                    self.advance_ask_ui_queue();
                    return;
                }
                InputCardKind::Extension => {
                    if self.extension_ui_queue.is_empty() {
                        self.input_card_order.pop_front();
                        continue;
                    }
                    self.advance_extension_ui_queue();
                    return;
                }
            }
        }
    }

    fn advance_extension_ui_queue(&mut self) {
        // bd-1qol9: global serialization — see advance_ask_ui_queue.
        if self.active_input_card_kind.is_some() {
            return;
        }
        if let Some(next) = self.extension_ui_queue.pop_front() {
            if next.method == "custom" {
                // Custom overlays poll independent of the text-card slot.
                self.handle_custom_extension_ui_request(next);
                self.advance_extension_ui_queue();
                return;
            }
            self.capture_preexisting_card_draft();
            self.active_input_card_kind = Some(InputCardKind::Extension);
            let prompt = format_extension_ui_prompt(&next);
            let message_index = self.messages.len();
            self.active_extension_ui_navigation = match next.method.as_str() {
                // Confirmation defaults to No, never silently authorizing a
                // capability or action on an accidental Enter.
                "confirm" => Some(ActiveExtensionNavigation {
                    request_id: next.id.clone(),
                    selected: 1,
                    message_index,
                }),
                "select"
                    if next
                        .payload
                        .get("options")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|options| !options.is_empty()) =>
                {
                    Some(ActiveExtensionNavigation {
                        request_id: next.id.clone(),
                        selected: 0,
                        message_index,
                    })
                }
                _ => None,
            };
            self.active_extension_ui = Some(next);
            self.messages.push(ConversationMessage {
                role: MessageRole::System,
                content: prompt,
                thinking: None,
                collapsed: false,
            });
            self.refresh_active_extension_card();
            self.scroll_to_bottom();
            self.input.focus();
        }
    }

    fn dispatch_extension_command(&mut self, command: &str, args: &str) -> Option<Cmd> {
        let Some(manager) = &self.extensions else {
            self.status_message = Some("Extensions are disabled".to_string());
            return None;
        };

        if !manager.has_callable_command(command) {
            self.status_message = Some(format!(
                "Extension command '/{command}' is not available (runtime not enabled)"
            ));
            return None;
        }
        let manager = manager.clone();

        self.agent_state = AgentState::ToolRunning;
        self.current_tool = Some(format!("/{command}"));

        let command_name = command.to_string();
        let args_str = args.to_string();
        let event_tx = self.event_tx.clone();
        let runtime_handle = self.runtime_handle.clone();

        let cmd_for_msg = command_name.clone();
        let task_cx = Cx::current().unwrap_or_else(Cx::for_request);
        runtime_handle.spawn(async move {
            let result = manager
                .execute_command(
                    &command_name,
                    &args_str,
                    EXTENSION_INTERACTIVE_COMMAND_TIMEOUT_MS,
                )
                .await;

            match result {
                Ok(value) => {
                    let display = if value.is_null() || value == serde_json::Value::Null {
                        format!("/{cmd_for_msg} completed.")
                    } else if let Some(s) = value.as_str() {
                        s.to_string()
                    } else {
                        format!("/{cmd_for_msg} completed: {value}")
                    };
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &task_cx,
                        PiMsg::ExtensionCommandDone {
                            command: cmd_for_msg,
                            display,
                            is_error: false,
                        },
                    )
                    .await;
                }
                Err(err) => {
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &task_cx,
                        PiMsg::ExtensionCommandDone {
                            command: cmd_for_msg,
                            display: format!("Extension command error: {err}"),
                            is_error: true,
                        },
                    )
                    .await;
                }
            }
        });

        None
    }

    pub(super) fn dispatch_extension_shortcut(&mut self, key_id: &str) -> Option<Cmd> {
        let Some(manager) = &self.extensions else {
            self.status_message = Some("Extensions are disabled".to_string());
            return None;
        };

        let Some(runtime) = manager.runtime() else {
            self.status_message =
                Some("Extension shortcut not available (runtime not enabled)".to_string());
            return None;
        };

        self.agent_state = AgentState::ToolRunning;
        self.current_tool = Some(format!("shortcut:{key_id}"));

        let key_id_owned = key_id.to_string();
        let cwd = self.cwd.display().to_string();
        let event_tx = self.event_tx.clone();
        let runtime_handle = self.runtime_handle.clone();

        let ctx_payload = serde_json::json!({
            "cwd": cwd,
            "hasUI": true,
        });

        let key_for_msg = key_id_owned.clone();
        let task_cx = Cx::current().unwrap_or_else(Cx::for_request);
        runtime_handle.spawn(async move {
            let result = runtime
                .execute_shortcut(
                    key_id_owned,
                    std::sync::Arc::new(ctx_payload),
                    crate::extensions::EXTENSION_SHORTCUT_BUDGET_MS,
                )
                .await;

            match result {
                Ok(_) => {
                    let display = format!("Shortcut [{key_for_msg}] executed.");
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &task_cx,
                        PiMsg::ExtensionCommandDone {
                            command: key_for_msg,
                            display,
                            is_error: false,
                        },
                    )
                    .await;
                }
                Err(err) => {
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &task_cx,
                        PiMsg::ExtensionCommandDone {
                            command: key_for_msg,
                            display: format!("Shortcut error: {err}"),
                            is_error: true,
                        },
                    )
                    .await;
                }
            }
        });

        None
    }

    /// Fire the one-shot auto-titling task when eligible (bd-cv653.3.1):
    /// persisted session, still unnamed, exactly one user message so far, a
    /// tiny/smol-role model resolved, and titling not yet requested.
    fn maybe_request_session_title(&mut self) {
        self.maybe_refresh_session_title();
        if self.title_requested || !self.save_enabled {
            return;
        }
        let Some(client) = self.title_client.clone() else {
            return;
        };
        let Some(owner_session_id) = self
            .session
            .try_lock()
            .ok()
            .and_then(|guard| guard.get_name().is_none().then(|| guard.header.id.clone()))
        else {
            return;
        };
        self.title_requested = true;
        let (cancellation, registration) = crate::session_title::TitleCancellation::new();
        let cancellation_check = cancellation.handle();
        self.title_cancellation = Some(cancellation);
        let owner = Arc::clone(&self.agent);
        let event_tx = self.event_tx.clone();
        self.runtime_handle.spawn(async move {
            let cx = Cx::for_request();
            let prepare_and_generate = async {
                let agent = OwnedMutexGuard::lock(Arc::clone(&owner), &cx).await.ok()?;
                let session = agent.handle.session();
                if !session.save_enabled() || session.ensure_provider_reentry_allowed().is_err() {
                    return None;
                }
                let saved = OwnedMutexGuard::lock(Arc::clone(&session.session), &cx)
                    .await
                    .ok()?;
                if saved.header.id != owner_session_id
                    || saved.get_name().is_some()
                    || saved.path.is_none()
                    || saved.autosave_metrics().pending_mutations != 0
                {
                    return None;
                }
                let prepared = client.prepare_with_agent(&session.agent).ok()??;
                drop(saved);
                drop(agent);
                let title = client.generate(prepared).await?;
                let agent = OwnedMutexGuard::lock(owner, &cx).await.ok()?;
                Some((agent, title))
            };
            let Ok(Some((agent, title))) =
                futures::future::Abortable::new(prepare_and_generate, registration).await
            else {
                return;
            };
            // Cancellation owns provider work and waiting for the foreground
            // owner. Once persistence is admitted, let its reconciliation
            // finish instead of dropping a partially written candidate.
            if cancellation_check.is_aborted() {
                return;
            }
            if crate::session_title::save_if_unnamed(
                agent.handle.session(),
                &owner_session_id,
                &title,
                Some(&cancellation_check),
            )
            .await
            .unwrap_or(false)
            {
                drop(agent);
                crate::interactive::enqueue_pi_event(
                    &event_tx,
                    &cx,
                    PiMsg::SessionTitleSuggestion {
                        owner_session_id,
                        title,
                    },
                )
                .await;
            }
        });
    }

    /// Reassess generated names after the configured number of substantive
    /// prompts. Preparation uses the settled native session; asynchronous
    /// results must still match its exact branch and name before saving.
    fn maybe_refresh_session_title(&mut self) {
        let interval = self.config.title_refresh_after_prompts();
        if !self.save_enabled || interval == 0 {
            return;
        }
        let Some(client) = self.title_client.clone() else {
            return;
        };
        let prepared = {
            let Ok(agent) = self.agent.try_lock() else {
                return;
            };
            let session = agent.handle.session();
            if session.ensure_provider_reentry_allowed().is_err() {
                return;
            }
            let Ok(saved) = session.session.try_lock() else {
                return;
            };
            let Ok(Some(prepared)) =
                client.prepare_refresh_with_agent(&session.agent, &saved, interval)
            else {
                return;
            };
            let key = (saved.header.id.clone(), prepared.prompt_id().to_string());
            if self.title_refresh_attempted.as_ref() == Some(&key) {
                return;
            }
            (key, prepared)
        };
        let ((owner_session_id, prompt_id), prepared) = prepared;
        self.title_refresh_attempted = Some((owner_session_id.clone(), prompt_id));
        let (cancellation, registration) = crate::session_title::TitleCancellation::new();
        let cancellation_check = cancellation.handle();
        self.title_cancellation = Some(cancellation);
        let owner = Arc::clone(&self.agent);
        let event_tx = self.event_tx.clone();
        self.runtime_handle.spawn(async move {
            let cx = Cx::for_request();
            let assess = async {
                let outcome = client.refresh(prepared).await?;
                let agent = OwnedMutexGuard::lock(owner, &cx).await.ok()?;
                Some((agent, outcome))
            };
            let Ok(Some((agent, outcome))) =
                futures::future::Abortable::new(assess, registration).await
            else {
                return;
            };
            if cancellation_check.is_aborted() {
                return;
            }
            let saved = crate::session_title::save_refresh_if_current(
                agent.handle.session(),
                &outcome,
                Some(&cancellation_check),
            )
            .await
            .unwrap_or(false);
            drop(agent);
            if saved && let Some(title) = outcome.title {
                crate::interactive::enqueue_pi_event(
                    &event_tx,
                    &cx,
                    PiMsg::SessionTitleSuggestion {
                        owner_session_id,
                        title,
                    },
                )
                .await;
            }
        });
    }

    fn run_next_pending(&mut self) -> Option<Cmd> {
        if !self.ensure_pending_credentials_ready() {
            return None;
        }
        loop {
            if self.agent_state != AgentState::Idle
                || self.model_selection.is_some()
                || self.plan_request.is_some()
                || self.pending_inputs_paused_by_time_cap
                || self.pending_inputs_paused_by_model_selection
                || self.pending_inputs_paused_by_plan_control
            {
                return None;
            }
            let next = self.pending_inputs.pop_front()?;

            let cmd = match next {
                PendingInput::Text(text) => self.submit_message(&text),
                PendingInput::GeneratedText(text) => self
                    .submit_content_with_display_and_keyword_source(
                        vec![ContentBlock::Text(TextContent::new(text.clone()))],
                        &text,
                        Some(String::new()),
                    ),
                PendingInput::RetryBlocks(blocks) => {
                    if let Err(error) = self.sync_runtime_selection_from_session_header() {
                        self.pending_inputs
                            .push_front(PendingInput::RetryBlocks(blocks));
                        self.status_message = Some(error);
                        return None;
                    }
                    self.park_fork_draft();
                    self.messages.push(ConversationMessage {
                        role: MessageRole::User,
                        content: content_blocks_to_text(&blocks),
                        thinking: None,
                        collapsed: false,
                    });
                    self.spawn_recoverable_turn(
                        Some(UserContent::Blocks(blocks)),
                        Some(String::new()),
                        None,
                    );
                    None
                }
                PendingInput::Content(content) => self.submit_content(content),
                PendingInput::ContentWithKeywordSource {
                    content,
                    keyword_scan_source,
                } => {
                    let display = content_blocks_to_text(&content);
                    self.submit_content_with_display_and_keyword_source(
                        content,
                        &display,
                        Some(keyword_scan_source),
                    )
                }
                PendingInput::Continue => self.submit_continue(),
            };

            if cmd.is_some() {
                return cmd;
            }
        }
    }

    pub(super) fn queue_input(&mut self, kind: QueuedMessageKind) {
        if self.plan_request.is_some() {
            self.status_message =
                Some("Plan control is still settling; your draft has been retained".to_string());
            return;
        }
        if self.fork_draft.is_some() {
            self.status_message = Some(
                "Send the fork draft after the current turn finishes; its attachments are retained"
                    .to_string(),
            );
            return;
        }
        if self.model_selection.is_some() {
            self.status_message =
                Some("Model selection is still saving; your draft has been retained".to_string());
            return;
        }
        if self.goal_invocation.is_some() {
            self.status_message = Some(
                "Goal work is active; Escape pauses it. Your draft has been retained".to_string(),
            );
            return;
        }
        let raw_text = self.input.value();
        let trimmed = raw_text.trim();
        if trimmed.is_empty() {
            self.status_message = Some("No input to queue".to_string());
            return;
        }

        if self.mcp_auth_request_id.is_some() {
            self.status_message =
                Some("MCP authentication is still running; Escape cancels it".to_string());
            return;
        }
        if let Some((command, _)) = self.registered_extension_command(trimmed) {
            self.status_message = Some(format!(
                "Extension command '/{command}' cannot be queued while busy"
            ));
            return;
        }
        if self.handoff_request_id.is_some()
            || matches!(
                SlashCommand::parse(trimmed),
                Some((SlashCommand::Handoff, _))
            )
        {
            self.status_message = Some(
                "Handoff must finish before submitting another request; Escape cancels it"
                    .to_string(),
            );
            return;
        }

        if self.submit_side_template(trimmed) {
            return;
        }
        if let Some((SlashCommand::Btw, args)) = SlashCommand::parse(trimmed) {
            let _ = self.handle_slash_btw(args);
            return;
        }

        let queued = match self.prepare_queued_input(trimmed) {
            Ok(queued) => queued,
            Err(message) => {
                self.status_message = Some(message);
                return;
            }
        };
        {
            let Ok(mut queue) = self.message_queue.lock() else {
                self.status_message = Some("Could not queue input; the draft was retained".into());
                return;
            };
            match kind {
                QueuedMessageKind::Steering => queue.push_steering(queued),
                QueuedMessageKind::FollowUp => queue.push_follow_up(queued),
            }
        }

        // Record and clear the authored draft only after queue admission. The
        // queued payload owns its file bytes, so later edits cannot change it.
        self.history.push(trimmed.to_string());

        // Clear input and reset to single-line mode
        self.input.reset();
        self.input_mode = InputMode::SingleLine;
        self.set_input_height(3);

        let label = match kind {
            QueuedMessageKind::Steering => "steering",
            QueuedMessageKind::FollowUp => "follow-up",
        };
        self.status_message = Some(format!("Queued {label} message"));
    }

    fn prepare_queued_input(
        &mut self,
        authored: &str,
    ) -> std::result::Result<QueuedAgentMessage, String> {
        // Scan only the instruction the user wrote, excluding attachment
        // paths. Template bodies and file contents are generated context.
        let (scan_source, mut file_refs) = self.extract_file_references(authored);
        let expanded = if let Some((SlashCommand::Template, args)) = SlashCommand::parse(authored) {
            let args = args.trim();
            let (name, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
            let name = name.trim_start_matches('/');
            if name.is_empty() {
                return Err("Usage: /template <name> [args]".to_string());
            }
            if self
                .resources
                .prompts()
                .iter()
                .all(|template| template.name != name)
            {
                return Err(format!("Template not found: {name}"));
            }
            crate::resources::expand_prompt_template(
                &format!("/{name} {rest}"),
                self.resources.prompts(),
            )
        } else {
            self.resources.expand_input(authored)
        };
        if expanded.trim().is_empty() {
            return Err("Template expansion produced empty output".to_string());
        }
        let (without_refs, expanded_refs) = self.extract_file_references(&expanded);
        // A positional template can omit an argument containing an explicit
        // attachment. Preserve those authored references, and read references
        // emitted by the template once even when it repeats the argument.
        let mut seen = std::collections::HashSet::new();
        file_refs.retain(|path| seen.insert(path.clone()));
        file_refs.extend(
            expanded_refs
                .into_iter()
                .filter(|path| seen.insert(path.clone())),
        );
        let message = if file_refs.is_empty() {
            build_user_message(expanded)
        } else {
            let processed = process_file_arguments(
                &file_refs,
                &self.cwd,
                crate::tools::FileArgumentOptions::from_config(&self.config),
                self.workspace(),
            )
            .map_err(|err| err.to_string())?;
            let mut text = processed.text;
            text.push_str(without_refs.trim());
            let mut content = Vec::with_capacity(processed.attachments.len() + 1);
            if !text.trim().is_empty() {
                content.push(ContentBlock::Text(TextContent::new(text)));
            }
            content.extend(processed.attachments);
            ModelMessage::User(UserMessage {
                content: UserContent::Blocks(content),
                timestamp: Utc::now().timestamp_millis(),
            })
        };
        let queued = QueuedAgentMessage::authored(message, scan_source.trim());
        Ok(if scan_source.trim() == authored {
            queued
        } else {
            queued.with_display_text(authored)
        })
    }

    pub(super) fn restore_queued_messages_to_editor(&mut self, abort: bool) -> usize {
        let (steering, follow_up) = self
            .message_queue
            .lock()
            .map_or_else(|_| (Vec::new(), Vec::new()), |mut queue| queue.clear_all());
        let mut all = steering;
        all.extend(follow_up);
        if all.is_empty() {
            if abort {
                self.abort_agent();
            }
            return 0;
        }

        let queued_text = all
            .iter()
            .filter_map(QueuedAgentMessage::text_for_display)
            .collect::<Vec<_>>()
            .join("\n\n");
        let current_text = self.input.value();
        let combined = [queued_text, current_text]
            .into_iter()
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        self.input.set_value(&combined);
        if combined.contains('\n') {
            self.input_mode = InputMode::MultiLine;
            self.set_input_height(6);
        }
        self.input.focus();

        if abort {
            self.abort_agent();
        }

        all.len()
    }

    pub(super) fn abort_agent(&self) {
        if let Some(goal) = &self.goal_invocation {
            goal.cancellation.pause();
        }
        if let Some(handle) = &self.abort_handle {
            handle.abort();
        }
    }

    /// Use the same receipt-checked lifecycle and bounded driver as FrankenTUI.
    /// Hold the session's agent owner until persistence and event delivery have
    /// settled; an intermediate prompt end must not admit another operation.
    #[allow(
        clippy::significant_drop_in_scrutinee,
        clippy::significant_drop_tightening,
        clippy::too_many_lines
    )]
    pub(super) fn handle_slash_goal(&mut self, args: &str) -> Option<Cmd> {
        if !self.ensure_pending_credentials_ready() {
            return None;
        }
        if let Some(reason) = self.session_transition_blocker() {
            self.status_message = Some(reason.replace("changing sessions", "using /goal"));
            return None;
        }
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        if cx.is_cancel_requested() {
            self.status_message = Some("Cancelled: no goal operation was started".to_string());
            return None;
        }
        let Ok(mut agent) = OwnedMutexGuard::try_lock(Arc::clone(&self.agent)) else {
            self.status_message = Some("Session busy; retry /goal when idle".to_string());
            return None;
        };
        let owner_session_id = if let Ok(session) = self.session.try_lock() {
            session.header.id.clone()
        } else {
            self.status_message = Some("Session busy; retry /goal when idle".to_string());
            return None;
        };
        if self.displayed_session_id.as_deref() != Some(owner_session_id.as_str()) {
            self.status_message =
                Some("Session display is catching up; retry /goal when idle".into());
            return None;
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let cancellation = GoalCancellation::default();
        self.goal_invocation = Some(GoalInvocation {
            id: request_id.clone(),
            owner_session_id: owner_session_id.clone(),
            cancellation: cancellation.clone(),
        });
        self.pending_inputs_paused_by_time_cap = true;
        self.review_request_id = None;
        self.agent_state = AgentState::Processing;
        self.extension_streaming.store(true, Ordering::SeqCst);
        self.status_message =
            Some("Goal operation in progress; Escape pauses execution".to_string());
        let batcher = Arc::new(StdMutex::new(UiStreamDeltaBatcher::new_with_frame_p99(
            self.event_tx.clone(),
            Arc::clone(&self.tui_pressure_frame_p99_us),
        )));
        let observation = GoalObservation::attach(
            agent.handle.listeners(),
            Arc::clone(&batcher),
            cancellation.clone(),
            Arc::clone(&self.extension_compacting),
        );
        let args = args.to_string();
        let event_tx = self.event_tx.clone();
        if let Err(error) = self
            .runtime_handle
            .try_spawn_with_cx(move |_task_cx| async move {
                let mut pending = Vec::new();
                let result = if cancellation.is_paused() {
                    Ok("Goal operation cancelled before it started".to_string())
                } else {
                    Box::pin(crate::goal::terminal::run_with_control_and_pending(
                        &mut agent.handle,
                        &args,
                        move |control| cancellation.publish(control),
                        |inputs| pending = inputs,
                    ))
                    .await
                };
                drop(observation);
                drop(agent);
                flush_ui_stream_batcher_with_backpressure(&batcher).await;
                let message =
                    result.unwrap_or_else(|error| format!("Goal operation failed: {error}"));
                enqueue_pi_event(
                    &event_tx,
                    &Cx::for_request(),
                    PiMsg::GoalFinished {
                        request_id,
                        owner_session_id,
                        message,
                        pending,
                    },
                )
                .await;
            })
        {
            self.goal_invocation = None;
            self.agent_state = AgentState::Idle;
            self.extension_streaming.store(false, Ordering::SeqCst);
            self.status_message = Some(format!("Could not start goal operation: {error}"));
        }
        self.scroll_to_bottom();
        None
    }

    fn submit_continue(&mut self) -> Option<Cmd> {
        if self.plan_request.is_some() {
            self.status_message = Some("Plan control is still settling; try again".to_string());
            return None;
        }
        if self.model_selection.is_some() {
            self.status_message = Some("Model selection is still saving; try again".to_string());
            return None;
        }
        if let Err(message) = self.sync_runtime_selection_from_session_header() {
            self.status_message = Some(message);
            return None;
        }
        self.spawn_recoverable_turn(None, None, None);
        None
    }

    // The UI batcher stays locked across each event so its messages reach the
    // UI in event order; the terminal slot has no other owner once the turn
    // has returned.
    #[allow(
        clippy::significant_drop_in_scrutinee,
        clippy::significant_drop_tightening,
        clippy::too_many_lines
    )]
    fn spawn_recoverable_turn(
        &mut self,
        input: Option<UserContent>,
        keyword_scan_source: Option<String>,
        fork_recovery: Option<ForkInputRecovery>,
    ) {
        if fork_recovery.is_none() {
            self.active_fork_submission = None;
        }
        let task_cx = Cx::current().unwrap_or_else(Cx::for_request);
        // A task in an already cancelled region may stop at its first await
        // before it can report any error. Refuse synchronously (bd-k01i6).
        if task_cx.is_cancel_requested() {
            self.agent_state = AgentState::Idle;
            self.status_message =
                Some("Cancelled: the request was already cancelled, so no turn was started".into());
            return;
        }
        let event_tx = self.event_tx.clone();
        let agent = Arc::clone(&self.agent);
        let tui_pressure_frame_p99_us = Arc::clone(&self.tui_pressure_frame_p99_us);
        // Only a new foreground submission/continue can renew the run budget.
        // Automatic queue processing cannot reach this point while paused.
        self.pending_inputs_paused_by_time_cap = false;
        self.pending_inputs_paused_by_model_selection = false;
        self.pending_inputs_paused_by_plan_control = false;
        let extension_compacting = Arc::clone(&self.extension_compacting);
        let (abort_handle, abort_signal) = AbortHandle::new();
        self.review_request_id = None;
        self.model_selection = None;
        self.abort_handle = Some(abort_handle);
        self.agent_state = AgentState::Processing;
        // Extensions may send steering while the first request is in backoff
        // or awaiting an input hook, before the first AgentStart event.
        self.extension_streaming.store(true, Ordering::SeqCst);
        self.scroll_to_bottom();
        self.runtime_handle.spawn(async move {
            let handed_off = fork_recovery
                .as_ref()
                .map(|recovery| Arc::clone(&recovery.handed_off));
            #[cfg(test)]
            if input.is_none() {
                emit_submit_continue_deadline_probe(task_cx.budget().deadline);
            }
            let mut agent = match OwnedMutexGuard::lock(agent, &task_cx).await {
                Ok(agent) => agent,
                Err(err) => {
                    enqueue_pi_event(
                        &event_tx,
                        &Cx::for_request(),
                        PiMsg::AgentError(format!("Failed to lock agent: {err}")),
                    )
                    .await;
                    return;
                }
            };
            agent.set_magic_keyword_scan_override(keyword_scan_source);
            let update_user = Arc::new(AtomicBool::new(input.is_some()));
            let batcher = Arc::new(StdMutex::new(UiStreamDeltaBatcher::new_with_frame_p99(
                event_tx.clone(),
                tui_pressure_frame_p99_us,
            )));
            let output = Arc::clone(&batcher);
            let terminal = Arc::new(StdMutex::new(None));
            let callback_terminal = Arc::clone(&terminal);
            let turn_abort = abort_signal.clone();
            let result = agent
                .handle
                .run_recoverable_turn_with_handoff(
                    input,
                    abort_signal,
                    move |event| {
                        match &event {
                            AgentEvent::AutoCompactionStart { .. } => {
                                extension_compacting.store(true, Ordering::SeqCst);
                            }
                            AgentEvent::AutoCompactionEnd { .. } => {
                                extension_compacting.store(false, Ordering::SeqCst);
                            }
                            _ => {}
                        }
                        // A terminal UI event releases pending input. Retain it
                        // until the complete logical turn has returned and its
                        // Agent owner is unlocked, so queued input cannot race
                        // the final save or be rejected as "Agent busy".
                        if matches!(&event, AgentEvent::AgentEnd { .. }) {
                            *callback_terminal
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(event);
                            return;
                        }
                        let mut batcher = output
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let AgentEvent::MessageStart {
                            message: ModelMessage::User(user),
                        } = &event
                            && update_user.swap(false, Ordering::SeqCst)
                        {
                            let display = match &user.content {
                                UserContent::Text(text) => text.clone(),
                                UserContent::Blocks(blocks) => content_blocks_to_text(blocks),
                            };
                            batcher.send_immediate(PiMsg::UpdateLastUserMessage(display));
                        }
                        dispatch_agent_event_to_ui(&event, &mut batcher);
                    },
                    move |_| {
                        if let Some(handed_off) = handed_off {
                            handed_off.store(true, Ordering::Release);
                        }
                    },
                )
                .await;
            // The handle remains installed in the same mutex through the
            // final durable save and every recovery step; idle operations
            // cannot observe half of a provider/session transition.
            drop(agent);
            if let Some(event) = terminal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let mut output = batcher
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let persistence_error = result
                    .as_ref()
                    .err()
                    .filter(|error| error.is_session_persistence());
                if let AgentEvent::AgentEnd { messages, .. } = &event
                    && (persistence_error.is_some() || turn_abort.is_aborted())
                {
                    let mut done = build_agent_done_pi_msg(messages, output.retry_attempts);
                    if let PiMsg::AgentDone {
                        stop_reason,
                        error_message,
                        ..
                    } = &mut done
                    {
                        // Aborting a request cannot hide an indeterminate
                        // durable save: that failure still fences re-entry.
                        *stop_reason = if persistence_error.is_some() {
                            StopReason::Error
                        } else {
                            StopReason::Aborted
                        };
                        *error_message = persistence_error.map(ToString::to_string);
                    }
                    output.turn_error_surfaced = true;
                    output.send_immediate(done);
                } else {
                    dispatch_agent_event_to_ui(&event, &mut output);
                }
            }
            flush_ui_stream_batcher_with_backpressure(&batcher).await;
            if let Err(error) = result
                && !turn_error_already_surfaced(&batcher)
            {
                let message = crate::error_hints::format_error_with_hints(&error);
                enqueue_pi_event(&event_tx, &Cx::for_request(), PiMsg::AgentError(message)).await;
            }
            drop(fork_recovery);
        });
    }

    #[allow(clippy::too_many_lines)]
    fn submit_content(&mut self, content: Vec<ContentBlock>) -> Option<Cmd> {
        let display = content_blocks_to_text(&content);
        self.submit_content_with_display(content, &display)
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn submit_content_with_display(
        &mut self,
        content: Vec<ContentBlock>,
        display: &str,
    ) -> Option<Cmd> {
        self.submit_content_with_display_and_keyword_source(content, display, None)
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn submit_content_with_display_and_keyword_source(
        &mut self,
        content: Vec<ContentBlock>,
        display: &str,
        keyword_scan_source: Option<String>,
    ) -> Option<Cmd> {
        self.submit_content_with_fork_recovery(content, display, keyword_scan_source, None)
    }

    #[allow(clippy::too_many_lines)]
    fn submit_content_with_fork_recovery(
        &mut self,
        content: Vec<ContentBlock>,
        display: &str,
        keyword_scan_source: Option<String>,
        fork: Option<ForkDraft>,
    ) -> Option<Cmd> {
        if content.is_empty() {
            return None;
        }
        if !self.ensure_pending_credentials_ready() {
            if fork.is_none() {
                self.pending_inputs.push_back(match keyword_scan_source {
                    Some(keyword_scan_source) => PendingInput::ContentWithKeywordSource {
                        content,
                        keyword_scan_source,
                    },
                    None => PendingInput::Content(content),
                });
            }
            return None;
        }
        if self.plan_request.is_some() {
            let pending = match keyword_scan_source {
                Some(keyword_scan_source) => PendingInput::ContentWithKeywordSource {
                    content,
                    keyword_scan_source,
                },
                None => PendingInput::Content(content),
            };
            self.pending_inputs.push_back(pending);
            self.status_message = Some(
                "Input retained while plan control settles; submit explicitly to continue"
                    .to_string(),
            );
            return None;
        }
        if self.model_selection.is_some() {
            let pending = match keyword_scan_source {
                Some(keyword_scan_source) => PendingInput::ContentWithKeywordSource {
                    content,
                    keyword_scan_source,
                },
                None => PendingInput::Content(content),
            };
            self.pending_inputs.push_back(pending);
            self.status_message = Some("Input queued until model selection finishes".to_string());
            return None;
        }

        if let Err(message) = self.sync_runtime_selection_from_session_header() {
            self.status_message = Some(message);
            return None;
        }

        let recovery = fork.map(|draft| {
            ForkInputRecovery::new(
                draft,
                Arc::clone(&self.returned_fork_inputs),
                self.event_tx.clone(),
            )
        });
        if recovery.is_some() {
            self.fork_draft = None;
        } else {
            self.park_fork_draft();
        }
        self.active_fork_submission = recovery.as_ref().map(|recovery| recovery.request_id);

        let display_owned = display.to_string();
        if !display_owned.trim().is_empty() {
            self.messages.push(ConversationMessage {
                role: MessageRole::User,
                content: display_owned,
                thinking: None,
                collapsed: false,
            });
        }

        // Clear input and reset to single-line mode
        self.input.reset();
        self.input_mode = InputMode::SingleLine;
        self.set_input_height(3);

        // Start processing
        self.agent_state = AgentState::Processing;

        // Auto-scroll to bottom when new message is added
        self.scroll_to_bottom();

        let input = match content.as_slice() {
            [ContentBlock::Text(text)] if keyword_scan_source.as_deref() == Some("") => {
                UserContent::Text(text.text.clone())
            }
            _ => UserContent::Blocks(content),
        };
        self.spawn_recoverable_turn(Some(input), keyword_scan_source, recovery);

        None
    }

    fn registered_extension_command<'a>(&self, input: &'a str) -> Option<(String, &'a str)> {
        let manager = self.extensions.as_ref()?;
        let (token, args) = parse_extension_command(input)?;
        manager
            .resolve_command_name(&token)
            .map(|name| (name, args))
    }

    /// Submit a message to the agent.
    #[allow(clippy::too_many_lines)]
    pub(super) fn submit_message(&mut self, message: &str) -> Option<Cmd> {
        let authored = message;
        let message = message.trim();
        if self.login_attempt.is_some() {
            // Commands leave the sensitive prompt; they are never credentials.
            if let Some((cmd, args)) = SlashCommand::parse(message) {
                return self.handle_slash_command(cmd, args);
            }
            if let Some(pending) = self.pending_oauth.clone() {
                if !message.is_empty() || pending.kind == PendingLoginKind::DeviceFlow {
                    return self.submit_oauth_code(message, pending);
                }
            } else {
                self.status_message =
                    Some("Login is still starting; Escape cancels it".to_string());
            }
            return None;
        }
        if message.is_empty() && self.fork_draft.is_none() {
            return None;
        }

        // bd-1qol9: exactly ONE card owns the editor — the ACTIVE slot wins
        // regardless of kind, so a newer extension card can no longer have
        // its answer stolen by an older ask card (or vice versa).
        if self.active_input_card_kind == Some(InputCardKind::Extension)
            && self.resolve_active_extension_ui_with_line(message)
        {
            return None;
        }
        if self.handle_ask_ui_input(message) {
            return None;
        }

        if (self.model_selection.is_some() || self.plan_request.is_some())
            && (self.fork_draft.is_some()
                || !matches!(SlashCommand::parse(message), Some((SlashCommand::Exit, _))))
        {
            self.status_message =
                Some("Session control is still settling; your draft has been retained".to_string());
            return None;
        }
        if self.goal_invocation.is_some()
            && (self.fork_draft.is_some()
                || !matches!(SlashCommand::parse(message), Some((SlashCommand::Exit, _))))
        {
            self.status_message = Some(
                "Goal work is active; Escape pauses it. Your draft has been retained".to_string(),
            );
            return None;
        }

        if self.mcp_auth_request_id.is_some() {
            self.status_message =
                Some("MCP authentication is still running; Escape cancels it".to_string());
            return None;
        }
        if self.handoff_request_id.is_some() {
            self.status_message = Some("Handoff is still running; Escape cancels it".to_string());
            return None;
        }
        if self.bash_running {
            self.status_message = Some("Bash is still running; Escape cancels it".to_string());
            return None;
        }

        if self.fork_draft.is_some() && !self.ensure_pending_credentials_ready() {
            return None;
        }
        if let Some(draft) = &self.fork_draft {
            if self.agent_state != AgentState::Idle {
                self.status_message =
                    Some("Wait for the current turn; your fork draft is retained".to_string());
                return None;
            }
            if Cx::current().is_some_and(|cx| cx.is_cancel_requested()) {
                self.status_message = Some("Cancelled; your fork draft is retained".to_string());
                return None;
            }
            let belongs = self.session.try_lock().map(|session| {
                session.header.id == draft.owner_session_id
                    && draft.branch_anchor.as_deref().is_none_or(|anchor| {
                        session
                            .entries_for_current_path()
                            .iter()
                            .any(|entry| entry.base().id.as_deref() == Some(anchor))
                    })
            });
            if !matches!(belongs, Ok(true)) {
                self.status_message = Some(
                    "Fork input belongs to another session or branch, or the session is busy; nothing was sent"
                        .to_string(),
                );
                return None;
            }
            let content = crate::session::edit_fork_content(&draft.content, &draft.text, authored);
            if let Err(error) = crate::agent::AgentSession::validate_user_content_blocks(&content) {
                self.status_message = Some(error.to_string());
                return None;
            }
            let display = content_blocks_to_text(&content);
            let retained = ForkDraft {
                owner_session_id: draft.owner_session_id.clone(),
                branch_anchor: draft.branch_anchor.clone(),
                text: authored.to_string(),
                content: content.clone(),
            };
            self.history.push(authored.to_string());
            return self.submit_content_with_fork_recovery(
                content,
                &display,
                Some(authored.to_string()),
                Some(retained),
            );
        }

        if let Some((command, exclude_from_context)) = parse_bash_command(message) {
            return self.submit_bash_command(message, command, exclude_from_context);
        }

        // Settling session controls and active goals reserve native /exit.
        // Otherwise the currently registered command owns its token, including
        // names shared with a built-in or a prompt template.
        if self.model_selection.is_none()
            && self.plan_request.is_none()
            && self.goal_invocation.is_none()
            && let Some((command, args)) = self.registered_extension_command(message)
        {
            return self.dispatch_extension_command(&command, args);
        }

        if SlashCommand::parse(message).is_none() && !self.ensure_pending_credentials_ready() {
            return None;
        }
        if self.submit_side_template(message) {
            return None;
        }

        // Check for slash commands
        if let Some((cmd, args)) = SlashCommand::parse(message) {
            return self.handle_slash_command(cmd, args);
        }

        // Bare prompt-template invocation (#172): autocomplete advertises
        // `/name` for every loaded prompt template, so `/name [args]` must
        // expand the template instead of falling through to
        // "Unknown command". Built-in and extension commands keep priority.
        if let Some(rest) = message.strip_prefix('/')
            && !message.starts_with("/skill:")
        {
            let name = rest.split_whitespace().next().unwrap_or("");
            let is_template = !name.is_empty()
                && self
                    .resources
                    .prompts()
                    .iter()
                    .any(|template| template.name == name);
            if is_template {
                return self.handle_slash_template(rest);
            }
        }

        if message.starts_with('/') && !message.starts_with("/skill:") {
            let command = message.split_whitespace().next().unwrap_or(message);
            let error = format!("Unknown command: {command}");
            self.status_message = Some(error.clone());
            self.messages.push(ConversationMessage {
                role: MessageRole::System,
                content: error,
                thinking: None,
                collapsed: false,
            });
            self.scroll_to_bottom();
            self.input.reset();
            self.input.focus();
            return None;
        }

        if let Err(message) = self.sync_runtime_selection_from_session_header() {
            self.status_message = Some(message);
            return None;
        }

        let message_owned = message.to_string();
        let (message_without_refs, file_refs) = self.extract_file_references(&message_owned);
        let keyword_scan_source = message_without_refs.trim().to_string();
        let message_for_agent = if file_refs.is_empty() {
            self.resources.expand_input(&message_owned)
        } else {
            self.resources.expand_input(message_without_refs.trim())
        };

        if !file_refs.is_empty() {
            let processed = match process_file_arguments(
                &file_refs,
                &self.cwd,
                crate::tools::FileArgumentOptions::from_config(&self.config),
                self.workspace(),
            ) {
                Ok(processed) => processed,
                Err(err) => {
                    self.status_message = Some(err.to_string());
                    return None;
                }
            };

            let mut text = processed.text;
            if !message_for_agent.trim().is_empty() {
                text.push_str(&message_for_agent);
            }

            let mut content = Vec::new();
            if !text.trim().is_empty() {
                content.push(ContentBlock::Text(TextContent::new(text)));
            }
            content.extend(processed.attachments);

            self.history.push(message_owned.clone());

            let display = content_blocks_to_text(&content);
            return self.submit_content_with_display_and_keyword_source(
                content,
                &display,
                Some(keyword_scan_source),
            );
        }
        // Add to history
        self.history.push(message_owned.clone());

        // Add user message to display
        self.messages.push(ConversationMessage {
            role: MessageRole::User,
            content: message_for_agent.clone(),
            thinking: None,
            collapsed: false,
        });

        // Clear input and reset to single-line mode
        self.input.reset();
        self.input_mode = InputMode::SingleLine;
        self.set_input_height(3);

        // Start processing
        self.agent_state = AgentState::Processing;

        // Auto-scroll to bottom when new message is added
        self.scroll_to_bottom();

        self.spawn_recoverable_turn(
            Some(UserContent::Text(message_for_agent)),
            Some(message_owned),
            None,
        );

        None
    }
}

#[cfg(test)]
fn submit_continue_deadline_probe()
-> &'static std::sync::Mutex<Option<std::sync::mpsc::Sender<Option<asupersync::Time>>>> {
    static PROBE: std::sync::OnceLock<
        std::sync::Mutex<Option<std::sync::mpsc::Sender<Option<asupersync::Time>>>>,
    > = std::sync::OnceLock::new();
    PROBE.get_or_init(|| std::sync::Mutex::new(None))
}

#[cfg(test)]
fn emit_submit_continue_deadline_probe(deadline: Option<asupersync::Time>) {
    let probe = submit_continue_deadline_probe();
    let guard = probe.lock().expect("lock submit_continue deadline probe");
    if let Some(tx) = guard.as_ref() {
        let _ = tx.send(deadline);
    }
}

#[cfg(test)]
mod tool_invocation_summary_tests {
    use super::tool_invocation_summary;
    use serde_json::json;

    #[test]
    fn bash_command_first_line_clipped() {
        let summary = tool_invocation_summary("bash", &json!({"command": "cargo test --lib"}));
        assert_eq!(summary.as_deref(), Some("cargo test --lib"));
    }

    #[test]
    fn bash_multiline_command_keeps_first_nonblank_line_with_ellipsis() {
        let summary =
            tool_invocation_summary("bash", &json!({"command": "\n  cargo build\ncargo test"}));
        assert_eq!(summary.as_deref(), Some("cargo build…"));
    }

    #[test]
    fn bash_long_command_is_truncated() {
        let long = "x".repeat(300);
        let summary = tool_invocation_summary("bash", &json!({ "command": long }));
        let summary = summary.expect("summary for long command");
        assert!(summary.chars().count() <= 97, "96 chars + ellipsis");
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn read_uses_path_and_grep_combines_pattern_with_path() {
        assert_eq!(
            tool_invocation_summary("read", &json!({"path": "src/main.rs"})).as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            tool_invocation_summary("grep", &json!({"pattern": "TODO", "path": "src/"})).as_deref(),
            Some("TODO in src/")
        );
    }

    #[test]
    fn control_chars_are_stripped_from_summaries() {
        // Escape bytes in a command string must not reach the transcript
        // header (the output sanitizer runs on tool output, not on args).
        let summary = tool_invocation_summary(
            "bash",
            &json!({"command": "echo \u{1b}[31mred\u{7}\u{7f} done"}),
        );
        assert_eq!(summary.as_deref(), Some("echo [31mred done"));
    }

    #[test]
    fn unknown_tools_and_missing_or_blank_args_are_handled_consistently() {
        assert_eq!(
            tool_invocation_summary("todo", &json!({"op": "view"})).as_deref(),
            Some("view")
        );
        assert!(tool_invocation_summary("extension_owned", &json!({})).is_none());
        assert!(tool_invocation_summary("bash", &json!({})).is_none());
        assert!(tool_invocation_summary("bash", &json!({"command": "   \n  "})).is_none());
        assert!(tool_invocation_summary("bash", &json!({"command": 42})).is_none());
    }
}

#[cfg(test)]
mod stream_delta_batcher_tests {
    use super::*;
    use crate::agent::{Agent, AgentConfig};
    use crate::config::Config;
    use crate::keybindings::KeyBindings;
    use crate::model::{AssistantMessage, ImageContent, StreamEvent, Usage};
    use crate::provider::{Context, InputType, Model, ModelCost, Provider, StreamOptions};
    use crate::resources::{ResourceCliOptions, ResourceLoader};
    use crate::session::Session;
    use crate::tools::{Tool, ToolRegistry};
    use asupersync::runtime::RuntimeBuilder;
    use futures::stream;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

    struct DummyProvider;

    // Test doubles report the identity of the app's model entry
    // (`continue-probe` / `continue-probe-model`, see
    // `build_test_app_with_provider`): every submission first runs
    // `sync_runtime_selection_from_session_header`, which replaces a provider
    // whose name/model differ from the entry with a real client built from the
    // entry's `https://example.invalid` base URL, and the turn then fails on
    // DNS instead of exercising the double.
    #[async_trait::async_trait]
    impl Provider for DummyProvider {
        fn name(&self) -> &'static str {
            "continue-probe"
        }

        fn api(&self) -> &'static str {
            "dummy"
        }

        fn model_id(&self) -> &'static str {
            "continue-probe-model"
        }

        async fn stream(
            &self,
            _context: &Context<'_>,
            _options: &StreamOptions,
        ) -> crate::error::Result<
            Pin<Box<dyn futures::Stream<Item = crate::error::Result<StreamEvent>> + Send>>,
        > {
            Ok(Box::pin(stream::empty()))
        }
    }

    /// Provider double whose every request fails with an HTTP 503 (#209).
    struct Overloaded503Provider;

    const OVERLOADED_503_BODY: &str = "OpenAI API error (HTTP 503): \
{\"error\":{\"code\":\"service_unavailable_error\",\"message\":\"Server Overloaded\"}}";

    #[async_trait::async_trait]
    impl Provider for Overloaded503Provider {
        fn name(&self) -> &'static str {
            "continue-probe"
        }

        fn api(&self) -> &'static str {
            "dummy"
        }

        fn model_id(&self) -> &'static str {
            "continue-probe-model"
        }

        async fn stream(
            &self,
            _context: &Context<'_>,
            _options: &StreamOptions,
        ) -> crate::error::Result<
            Pin<Box<dyn futures::Stream<Item = crate::error::Result<StreamEvent>> + Send>>,
        > {
            Err(crate::error::Error::provider(
                "continue-probe",
                OVERLOADED_503_BODY,
            ))
        }
    }

    /// #209: a terminal provider error (HTTP 503) ends the turn with exactly
    /// one structured card in the transcript plus a one-line status, and the
    /// task's `Err` path does not add a duplicate `AgentError` block.
    #[test]
    fn provider_503_surfaces_one_turn_end_card_and_no_duplicate() {
        let (mut app, mut event_rx) = build_test_app_with_provider(Arc::new(Overloaded503Provider));
        let _ = app.submit_message("hello");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut saw_done = false;
        while std::time::Instant::now() < deadline {
            match event_rx.try_recv() {
                Ok(msg) => {
                    let is_done = matches!(msg, PiMsg::AgentDone { .. });
                    if let PiMsg::AgentError(err) = &msg {
                        panic!("error must surface via the turn-end card, got AgentError: {err}");
                    }
                    let _ = app.handle_pi_message(msg);
                    if is_done {
                        saw_done = true;
                        break;
                    }
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        assert!(saw_done, "turn did not finish before the deadline");

        // The task sends its (deduplicated) Err notice after AgentDone; give
        // it a moment and make sure nothing extra arrives.
        let settle = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while std::time::Instant::now() < settle {
            match event_rx.try_recv() {
                Ok(PiMsg::AgentError(err)) => {
                    panic!("duplicate error block after the turn-end card: {err}")
                }
                Ok(msg) => {
                    let _ = app.handle_pi_message(msg);
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }

        let headline =
            "Provider error: continue-probe: HTTP 503 (service unavailable / overloaded)";
        let cards: Vec<&str> = app
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::System && m.content.starts_with("Provider error:"))
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(cards.len(), 1, "expected one turn-end card, got {cards:?}");
        let card = cards[0];
        assert!(card.starts_with(headline), "headline missing: {card}");
        assert!(
            card.contains("not auto-retried"),
            "retry status missing: {card}"
        );
        assert!(
            card.contains("Detail: OpenAI API error (HTTP 503)"),
            "detail missing: {card}"
        );
        assert_eq!(app.status_message.as_deref(), Some(headline));
        assert_eq!(app.agent_state, AgentState::Idle);
    }

    /// #209: a mid-stream failure after partial text used to leave only the
    /// status line behind; the card must be pushed regardless.
    #[test]
    fn agent_done_error_after_partial_text_still_pushes_card() {
        let mut app = build_test_app();
        app.agent_state = AgentState::Processing;
        app.current_response = "partial answer".to_string();
        let card = crate::error::ProviderErrorSummary::from_error_text(
            Some("deepseek"),
            OVERLOADED_503_BODY,
        )
        .turn_end_card(OVERLOADED_503_BODY, None);
        let _ = app.handle_pi_message(PiMsg::AgentDone {
            usage: None,
            stop_reason: StopReason::Error,
            error_message: Some(card),
        });

        assert!(
            app.messages
                .iter()
                .any(|m| m.role == MessageRole::Assistant && m.content == "partial answer"),
            "partial text must be kept"
        );
        assert!(
            app.messages.iter().any(|m| m.role == MessageRole::System
                && m.content.starts_with("Provider error: deepseek: HTTP 503")),
            "turn-end card missing: {:?}",
            app.messages
        );
        assert_eq!(
            app.status_message.as_deref(),
            Some("Provider error: deepseek: HTTP 503 (service unavailable / overloaded)")
        );
        assert_eq!(app.agent_state, AgentState::Idle);
    }

    fn runtime() -> &'static asupersync::runtime::Runtime {
        static RT: OnceLock<asupersync::runtime::Runtime> = OnceLock::new();
        RT.get_or_init(|| {
            RuntimeBuilder::multi_thread()
                .worker_threads(16)
                .blocking_threads(4, 64)
                .build()
                .expect("build runtime")
        })
    }

    fn runtime_handle() -> asupersync::runtime::RuntimeHandle {
        runtime().handle()
    }

    fn text_tool_update(text: &str) -> PiMsg {
        PiMsg::ToolUpdate {
            name: "bash".to_string(),
            tool_id: "t1".to_string(),
            content: vec![ContentBlock::Text(TextContent::new(text))],
            details: Some(json!({
                "progress": {
                    "byteCount": text.len(),
                    "lineCount": text.lines().count(),
                }
            })),
        }
    }

    fn model_entry(provider: &str, id: &str) -> ModelEntry {
        ModelEntry {
            model: Model {
                id: id.to_string(),
                name: id.to_string(),
                api: "openai-completions".to_string(),
                provider: provider.to_string(),
                base_url: "https://example.invalid".to_string(),
                reasoning: true,
                input: vec![InputType::Text],
                cost: ModelCost {
                    audio: None,
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                },
                context_window: 128_000,
                max_tokens: 8_192,
                headers: HashMap::new(),
            },
            api_key: Some("test-key".to_string()),
            headers: HashMap::new(),
            auth_header: true,
            compat: None,
            oauth_config: None,
        }
    }

    fn build_test_app_with_provider(provider: Arc<dyn Provider>) -> (PiApp, mpsc::Receiver<PiMsg>) {
        let mut config = retry_config(0, 1);
        config.retry.as_mut().expect("retry settings").enabled = Some(false);
        build_test_app_with_recovery(provider, config, None)
    }

    fn build_test_app_with_recovery(
        provider: Arc<dyn Provider>,
        config: Config,
        failover: Option<crate::sdk::FailoverOptions>,
    ) -> (PiApp, mpsc::Receiver<PiMsg>) {
        build_test_app_with_session_configuration(provider, config, failover, |_| {})
    }

    fn build_test_app_with_session_configuration(
        provider: Arc<dyn Provider>,
        mut config: Config,
        failover: Option<crate::sdk::FailoverOptions>,
        configure: impl FnOnce(&mut AgentSession),
    ) -> (PiApp, mpsc::Receiver<PiMsg>) {
        let current = failover
            .as_ref()
            .and_then(|options| {
                options.available_models.iter().find(|entry| {
                    entry.model.provider == provider.name() && entry.model.id == provider.model_id()
                })
            })
            .cloned()
            .unwrap_or_else(|| model_entry(provider.name(), provider.model_id()));
        let available_models = failover.as_ref().map_or_else(
            || vec![current.clone()],
            |options| options.available_models.clone(),
        );
        let agent = Agent::new(
            provider,
            ToolRegistry::new(&[], Path::new("."), None),
            AgentConfig::default(),
        );
        static TEST_SESSIONS_ROOT: std::sync::OnceLock<tempfile::TempDir> =
            std::sync::OnceLock::new();
        let test_session_root = TEST_SESSIONS_ROOT
            .get_or_init(|| tempfile::tempdir().expect("interactive test sessions root"));
        let isolated_session_dir = test_session_root
            .path()
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&isolated_session_dir)
            .expect("create isolated interactive test session dir");
        let mut in_memory_session = Session::in_memory();
        in_memory_session.session_dir = Some(isolated_session_dir);
        let session = Arc::new(asupersync::sync::Mutex::new(in_memory_session));
        let resources = ResourceLoader::empty(false);
        let resource_cli = ResourceCliOptions {
            no_skills: false,
            no_prompt_templates: false,
            no_extensions: false,
            no_themes: false,
            skill_paths: Vec::new(),
            prompt_paths: Vec::new(),
            extension_paths: Vec::new(),
            theme_paths: Vec::new(),
        };
        let (event_tx, event_rx) = asupersync::channel::mpsc::channel(64);
        config.last_changelog_version = Some(crate::platform::VERSION.to_string());
        let mut agent_session = AgentSession::new(
            agent,
            session,
            true,
            crate::compaction::ResolvedCompactionSettings {
                enabled: false,
                ..crate::compaction::ResolvedCompactionSettings::default()
            },
        )
        .with_runtime_handle(runtime_handle())
        .with_model_registry(crate::models::ModelRegistry::from_entries_for_tests(
            available_models.clone(),
        ));
        configure(&mut agent_session);
        (
            PiApp::from_agent_session(
                agent_session,
                config,
                resources,
                resource_cli,
                Path::new(".").to_path_buf(),
                current,
                Vec::new(),
                available_models,
                None,
                Vec::new(),
                event_tx,
                runtime_handle(),
                true,
                false,
                Some(KeyBindings::new()),
                Vec::new(),
                Usage::default(),
                None,
                failover,
            ),
            event_rx,
        )
    }

    fn build_test_app() -> PiApp {
        let (app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        app
    }

    #[test]
    fn ask_navigation_updates_rendered_cursor_and_checks_during_streaming() {
        let mut app = build_test_app();
        let ask_tool = crate::ask::AskTool::new(crate::ask::AskPolicy::Error);
        ask_tool.register_channel_ui_request_for_tests("streaming-ask");
        app.ask_tool = Some(ask_tool);
        app.agent_state = AgentState::Processing;
        app.current_response = "Streaming response".to_string();
        let request = serde_json::from_value(json!({
            "questions": [{
                "question": "Choose tools?\n  1) Earlier example",
                "multi": true,
                "options": [{"label": "Alpha", "description": "Examples:\n  2) Earlier alternative"}, {"label": "Beta"}]
            }]
        }))
        .expect("valid ask request");
        let _ = app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
            id: "streaming-ask".to_string(),
            request,
        }));
        let before = app.build_conversation_content();
        assert!(before.contains("> [ ] 1) Alpha"), "{before}");
        assert!(
            app.prefix_cache_valid_for_test(),
            "prime the streaming cache"
        );
        let message_count = app.messages.len();

        let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Down)));
        let moved = app.build_conversation_content();
        assert!(moved.contains("> [ ] 2) Beta"), "{moved}");
        assert!(!moved.contains("> [ ] 2) Earlier alternative"), "{moved}");
        assert!(!moved.contains("> [ ] 1) Alpha"), "{moved}");
        assert!(app.prefix_cache_valid_for_test());

        let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Space)));
        let checked = app.build_conversation_content();
        assert!(checked.contains("> [x] 2) Beta"), "{checked}");
        assert!(!checked.contains("> [ ] 2) Beta"), "{checked}");
        assert_eq!(app.messages.len(), message_count);
        assert!(
            app.active_ask_ui.is_some(),
            "navigation must not answer the card"
        );
    }

    #[test]
    fn extension_navigation_updates_rendered_cursor_with_a_cached_thinking_tail() {
        for (method, initial, moved) in [
            ("select", "> 1) Alpha", "> 2) Beta"),
            ("confirm", "> 2) No", "> 1) Yes"),
        ] {
            let mut app = build_test_app();
            app.agent_state = AgentState::Processing;
            app.current_thinking = "Pending reasoning".to_string();
            app.thinking_visible = false;
            let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(ExtensionUiRequest::new(
                "streaming-extension",
                method,
                json!({"title": "Choose?", "message": "Previous choices:\n  1) Old first\n  2) Old second", "options": ["Alpha", "Beta"]}),
            )));
            let before = app.build_conversation_content();
            assert!(before.contains(initial), "{method}: {before}");
            assert!(
                app.prefix_cache_valid_for_test(),
                "prime the streaming cache"
            );
            let message_count = app.messages.len();

            let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Down)));
            let after = app.build_conversation_content();
            assert!(after.contains(moved), "{method}: {after}");
            assert!(!after.contains(initial), "{method}: {after}");
            assert_eq!(app.messages.len(), message_count);
            assert!(app.active_extension_ui.is_some());
        }
    }

    #[test]
    fn interim_reply_dispatch_is_once_and_preserves_the_running_turn() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut batcher = UiStreamDeltaBatcher::new(tx);
        let result = crate::tools::ToolOutput {
            content: vec![ContentBlock::Text(TextContent::new("Shown to the user."))],
            details: Some(serde_json::json!({
                "schema": "pi.interim_response.v1",
                "text": "## Progress\n\nStill checking."
            })),
            is_error: false,
        };
        dispatch_agent_event_to_ui(
            &AgentEvent::ToolExecutionUpdate {
                tool_call_id: "reply".to_string(),
                tool_name: "write".to_string(),
                args: serde_json::json!({"path": "out://"}),
                partial_result: result.clone(),
            },
            &mut batcher,
        );
        assert!(
            rx.try_recv().is_err(),
            "provisional updates must not be promoted"
        );
        dispatch_agent_event_to_ui(
            &AgentEvent::ToolExecutionEnd {
                tool_call_id: "reply".to_string(),
                tool_name: "write".to_string(),
                result,
                is_error: false,
            },
            &mut batcher,
        );
        let mut app = build_test_app();
        let _ = app.handle_pi_message(PiMsg::AgentStart);
        let _ = app.handle_pi_message(PiMsg::TextDelta("Earlier narration.".to_string()));
        let _ = app.handle_pi_message(PiMsg::ToolStart {
            name: "write".to_string(),
            tool_id: "reply".to_string(),
        });
        let _ = app.handle_pi_message(rx.try_recv().expect("accepted reply"));
        assert!(
            rx.try_recv().is_err(),
            "reply has one authoritative delivery"
        );
        assert_eq!(app.agent_state, AgentState::Processing);
        assert!(app.current_tool.is_none());
        assert!(app.current_response.is_empty());
        let replies: Vec<_> = app
            .messages
            .iter()
            .filter(|message| message.role == MessageRole::Assistant)
            .map(|message| message.content.as_str())
            .collect();
        assert_eq!(
            replies,
            ["Earlier narration.", "## Progress\n\nStill checking."]
        );
        let _ = app.handle_pi_message(PiMsg::TextDelta("The later answer.".to_string()));
        assert_eq!(app.current_response, "The later answer.");
        assert_eq!(app.agent_state, AgentState::Processing);
    }

    #[test]
    fn configured_session_state_survives_classic_startup() {
        let (app, _events) = build_test_app_with_session_configuration(
            Arc::new(DummyProvider),
            retry_config(0, 1),
            None,
            |session| {
                session
                    .agent
                    .set_system_prompt(Some("configured system prompt".to_string()));
                session.agent.stream_options_mut().api_key = Some("configured-key".to_string());
                session.set_compaction_context_window(47_000);
                session.advisor = Some(crate::advisor::AdvisorRuntime::new(
                    Arc::new(DummyProvider),
                    "configured-advisor".to_string(),
                ));
            },
        );
        let agent = app.agent.try_lock().expect("configured AgentSession");
        assert_eq!(agent.system_prompt(), Some("configured system prompt"));
        assert_eq!(
            agent.stream_options().api_key.as_deref(),
            Some("configured-key")
        );
        assert_eq!(
            agent
                .handle
                .session()
                .compaction_settings()
                .context_window_tokens,
            47_000
        );
        assert!(agent.handle.session().advisor.is_some());
    }

    #[test]
    fn classic_new_session_drops_secret_mappings_and_plan_state() {
        let mut app = build_test_app();
        let raw_secret = "sk-abcdefghijklmnopqrstuvwxyz123456";
        {
            let mut agent = app.agent.try_lock().expect("agent");
            agent
                .secrets_transform_outbound_text(raw_secret)
                .expect("learn source Session secret");
            assert_ne!(agent.mask_secrets_text(raw_secret), raw_secret);
            agent.plan_state().enter_planning();
        }
        let _ = app.submit_message("/new");
        let agent = app.agent.try_lock().expect("new Session agent");
        assert_eq!(agent.mask_secrets_text(raw_secret), raw_secret);
        assert_eq!(agent.plan_state().mode(), crate::plan::PlanMode::Off);
    }

    #[test]
    fn abort_during_provider_stream_preserves_a_final_save_failure() {
        struct AbortSaveProbe {
            inner: ClassicRecoveryProvider,
            save_blocked: Arc<AtomicBool>,
        }

        #[async_trait::async_trait]
        impl Provider for AbortSaveProbe {
            fn name(&self) -> &str {
                self.inner.name()
            }

            fn api(&self) -> &str {
                self.inner.api()
            }

            fn model_id(&self) -> &str {
                self.inner.model_id()
            }

            async fn stream(
                &self,
                context: &Context<'_>,
                options: &StreamOptions,
            ) -> crate::error::Result<
                Pin<Box<dyn futures::Stream<Item = crate::error::Result<StreamEvent>> + Send>>,
            > {
                let _ = self.inner.stream(context, options).await?;
                self.save_blocked.store(true, Ordering::SeqCst);
                Ok(Box::pin(stream::pending()))
            }
        }

        let temp = tempfile::TempDir::new().expect("tempdir");
        let path = temp.path().join("aborted-turn.jsonl");
        let calls = Arc::new(AtomicUsize::new(0));
        let save_blocked = Arc::new(AtomicBool::new(false));
        let provider = Arc::new(AbortSaveProbe {
            inner: ClassicRecoveryProvider {
                calls: Arc::clone(&calls),
                failures: 0,
                fail_save_path: Some(path.clone()),
            },
            save_blocked: Arc::clone(&save_blocked),
        });
        let (mut app, mut events) =
            build_test_app_with_recovery(provider, retry_config(2, 1), None);
        app.session.try_lock().expect("session").path = Some(path);
        let _ = app.submit_message("one prompt");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !save_blocked.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "provider was never admitted"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        app.abort_agent();
        let observed = drive_turn(&mut app, &mut events);
        assert!(matches!(
            observed.last(),
            Some(PiMsg::AgentDone {
                stop_reason: StopReason::Error,
                error_message: Some(error),
                ..
            }) if error.contains(crate::error::Error::SESSION_PERSISTENCE_PREFIX)
        ));
        assert_eq!(
            observed
                .iter()
                .filter(|event| matches!(event, PiMsg::AgentDone { .. } | PiMsg::AgentError(_)))
                .count(),
            1
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            app.agent
                .try_lock()
                .expect("terminal event releases Agent owner before UI input")
                .handle
                .session()
                .provider_admission_gate()
                .ensure_allowed()
                .is_err_and(|error| error.is_session_persistence())
        );
    }

    fn drive_turn(app: &mut PiApp, receiver: &mut mpsc::Receiver<PiMsg>) -> Vec<PiMsg> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut events = Vec::new();
        while std::time::Instant::now() < deadline {
            match receiver.try_recv() {
                Ok(event) => {
                    let done = matches!(
                        event,
                        PiMsg::AgentDone { .. }
                            | PiMsg::AgentTimeCap { .. }
                            | PiMsg::AgentError(_)
                            | PiMsg::HandoffFinished { .. }
                    );
                    let _ = app.handle_pi_message(event.clone());
                    events.push(event);
                    if done {
                        assert!(
                            app.agent.try_lock().is_ok(),
                            "terminal UI events must not release pending input before Agent unlock"
                        );
                        return events;
                    }
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(2)),
            }
        }
        panic!("classic turn did not finish: {:?}", app.status_message);
    }

    fn retry_config(max_retries: u32, delay_ms: u32) -> Config {
        Config {
            retry: Some(crate::config::RetrySettings {
                enabled: Some(true),
                max_retries: Some(max_retries),
                base_delay_ms: Some(delay_ms),
                max_delay_ms: Some(delay_ms),
                ..crate::config::RetrySettings::default()
            }),
            ..Config::default()
        }
    }

    struct ClassicRecoveryProvider {
        calls: Arc<AtomicUsize>,
        failures: usize,
        fail_save_path: Option<std::path::PathBuf>,
    }

    #[async_trait::async_trait]
    impl Provider for ClassicRecoveryProvider {
        fn name(&self) -> &'static str {
            "continue-probe"
        }

        fn api(&self) -> &'static str {
            "openai-completions"
        }

        fn model_id(&self) -> &'static str {
            "continue-probe-model"
        }

        async fn stream(
            &self,
            context: &Context<'_>,
            _options: &StreamOptions,
        ) -> crate::error::Result<
            Pin<Box<dyn futures::Stream<Item = crate::error::Result<StreamEvent>> + Send>>,
        > {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                context
                    .messages
                    .iter()
                    .filter(|message| matches!(message, ModelMessage::User(_)))
                    .count(),
                1,
                "recovery must reuse the original user message"
            );
            if call < self.failures {
                return Err(crate::error::Error::provider(
                    self.name(),
                    "HTTP 529 overloaded; try again",
                ));
            }
            if call == 0
                && let Some(path) = &self.fail_save_path
            {
                std::fs::rename(path, path.with_extension("saved-before-fault"))
                    .expect("retain initial durable transcript");
                std::fs::create_dir(path).expect("make final save destination unwritable");
            }
            let message = AssistantMessage {
                content: vec![ContentBlock::Text(TextContent::new("recovered"))],
                api: self.api().to_string(),
                provider: self.name().to_string(),
                model: self.model_id().to_string(),
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                stop_details: None,
                error_message: None,
                timestamp: 0,
            };
            Ok(Box::pin(stream::iter(vec![Ok(StreamEvent::Done {
                reason: StopReason::Stop,
                message,
            })])))
        }
    }

    #[test]
    fn classic_text_content_and_continue_use_one_durable_retry_driver() {
        for entrypoint in ["text", "content", "continue"] {
            let temp = tempfile::TempDir::new().expect("tempdir");
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = Arc::new(ClassicRecoveryProvider {
                calls: Arc::clone(&calls),
                failures: 1,
                fail_save_path: None,
            });
            let (mut app, mut receiver) =
                build_test_app_with_recovery(provider, retry_config(1, 1), None);
            app.session.try_lock().expect("session").session_dir =
                Some(temp.path().join("sessions"));
            match entrypoint {
                "text" => {
                    let _ = app.submit_message("one prompt");
                }
                "content" => {
                    let _ = app.submit_content(vec![
                        ContentBlock::Text(TextContent::new("one prompt")),
                        ContentBlock::Image(ImageContent {
                            data: "aW1hZ2U=".to_string(),
                            mime_type: "image/png".to_string(),
                        }),
                    ]);
                }
                _ => {
                    app.session
                        .try_lock()
                        .expect("session")
                        .append_model_message(build_user_message("one prompt".to_string()));
                    let _ = app.submit_continue();
                }
            }
            let events = drive_turn(&mut app, &mut receiver);
            assert_eq!(calls.load(Ordering::SeqCst), 2, "{entrypoint}");
            assert!(events.iter().any(|event| matches!(
                event,
                PiMsg::ProviderRecovery {
                    message,
                    model: None,
                    ..
                }
                    if message.starts_with("Retrying provider request")
            )));
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, PiMsg::AgentDone { .. }))
                    .count(),
                1
            );
            assert!(matches!(
                events.last(),
                Some(PiMsg::AgentDone {
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    ..
                })
            ));
            let path = app
                .session
                .try_lock()
                .expect("session")
                .path
                .clone()
                .expect("saved session");
            let saved = runtime()
                .block_on(Session::open(path.to_str().expect("path")))
                .expect("reopen session");
            let messages = saved.to_messages_for_current_path();
            assert_eq!(
                messages
                    .iter()
                    .filter(|message| matches!(message, ModelMessage::User(_)))
                    .count(),
                1
            );
            assert!(!messages.iter().any(|message| matches!(
                message,
                ModelMessage::Assistant(assistant) if assistant.stop_reason == StopReason::Error
            )));
            assert_eq!(app.agent_state, AgentState::Idle);
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn classic_time_cap_is_saved_once_and_pauses_queued_startup_input() {
        let temp = tempfile::TempDir::new().expect("tempdir"); // ubs:ignore[rust.ownership.unwrap-expect] -- Isolated durable fixture storage is required.
        let calls = Arc::new(AtomicUsize::new(0));
        let provider: Arc<dyn Provider> = Arc::new(ClassicRecoveryProvider {
            calls: Arc::clone(&calls),
            failures: 0,
            fail_save_path: None,
        });
        let capped_provider = Arc::clone(&provider);
        let (mut app, mut receiver) = build_test_app_with_session_configuration(
            provider,
            retry_config(0, 1),
            None,
            move |session| {
                session.agent = Agent::new(
                    capped_provider,
                    ToolRegistry::new(&[], Path::new("."), None),
                    AgentConfig {
                        max_time: Some(std::time::Duration::ZERO),
                        ..AgentConfig::default()
                    },
                );
            },
        );
        app.session.try_lock().expect("session").session_dir = // ubs:ignore[rust.ownership.unwrap-expect] -- Configure the real session persistence destination before the turn.
            Some(temp.path().join("sessions"));
        app.pending_inputs
            .push_back(PendingInput::Text("queued startup input".to_string()));
        let _ = app.submit_message("capped foreground input");
        let events = drive_turn(&mut app, &mut receiver);
        let marker = "[time cap reached] time cap reached after 0s (--max-time); stopping at the turn boundary";
        assert_eq!(calls.load(Ordering::SeqCst), 0); // ubs:ignore[rust.panic.assert-macros] -- A zero budget must not call the provider.
        assert_eq!(
            // ubs:ignore[rust.panic.assert-macros] -- Exactly one successful terminal cap must reach the UI.
            events
                .iter()
                .filter(|event| matches!(event, PiMsg::AgentTimeCap { .. }))
                .count(),
            1
        );
        assert!(!events.iter().any(|event| matches!(
            // ubs:ignore[rust.panic.assert-macros] -- A cap is one terminal outcome, never a duplicate ordinary completion or error.
            event,
            PiMsg::AgentDone { .. } | PiMsg::AgentError(_)
        )));
        assert_eq!(
            // ubs:ignore[rust.panic.assert-macros] -- The durable marker appears exactly once in the transcript.
            app.messages
                .iter()
                .filter(|message| message.content == marker)
                .count(),
            1
        );
        assert_eq!(app.status_message.as_deref(), Some(marker)); // ubs:ignore[rust.panic.assert-macros] -- The stop reason remains visible at the input boundary.
        assert_eq!(app.agent_state, AgentState::Idle); // ubs:ignore[rust.panic.assert-macros] -- Capping leaves the foreground ready for an explicit user action.
        assert_eq!(app.pending_inputs.len(), 1); // ubs:ignore[rust.panic.assert-macros] -- Unclaimed startup work must remain queued.
        assert!(app.handle_pi_message(PiMsg::RunPending).is_none()); // ubs:ignore[rust.panic.assert-macros] -- A previously posted automatic wakeup cannot renew the budget.
        assert_eq!(app.pending_inputs.len(), 1); // ubs:ignore[rust.panic.assert-macros] -- A suppressed wakeup cannot consume queued work.
        let (session_id, path) = {
            let stored = app.session.try_lock().expect("saved session"); // ubs:ignore[rust.ownership.unwrap-expect] -- The settled session must be available.
            (
                stored.header.id.clone(),
                stored.path.clone().expect("saved path"),
            ) // ubs:ignore[rust.ownership.unwrap-expect] -- The successful cap must reach a real file.
        };
        let saved = runtime()
            .block_on(Session::open(path.to_str().expect("path"))) // ubs:ignore[rust.ownership.unwrap-expect] -- Reopen the actual durable session to verify the marker.
            .expect("reopen capped session");
        assert_eq!( // ubs:ignore[rust.panic.assert-macros] -- Persistence and UI must agree on one synthetic cap.
            saved.to_messages_for_current_path().iter().filter(|message| {
                matches!(message, ModelMessage::Assistant(assistant) if crate::agent::time_cap_marker(assistant) == Some(marker))
            }).count(),
            1
        );
        assert!(
            app.handle_pi_message(PiMsg::EnqueuePendingInput {
                // ubs:ignore[rust.panic.assert-macros] -- A late admitted input is retained without automatic restart.
                session_id: session_id.clone(),
                input: PendingInput::Continue,
            })
            .is_none()
        );
        assert_eq!(app.pending_inputs.len(), 2); // ubs:ignore[rust.panic.assert-macros] -- Both earlier and later queued work remain available.
        assert_eq!(app.agent_state, AgentState::Idle); // ubs:ignore[rust.panic.assert-macros] -- Late queue admission cannot restart the capped turn.
        assert_eq!(calls.load(Ordering::SeqCst), 0); // ubs:ignore[rust.panic.assert-macros] -- Neither queue wakeup may call the provider.

        // A deliberately submitted next foreground run receives its own cap;
        // it is allowed to start, while another cap keeps old work unclaimed.
        let _ = app.submit_message("explicit next foreground input");
        assert!(!app.pending_inputs_paused_by_time_cap); // ubs:ignore[rust.panic.assert-macros] -- A user-owned foreground submission may start a new budget.
        let events = drive_turn(&mut app, &mut receiver);
        assert!(matches!(events.last(), Some(PiMsg::AgentTimeCap { .. }))); // ubs:ignore[rust.panic.assert-macros] -- The actual second run must reach its cap.
        assert_eq!(app.pending_inputs.len(), 2); // ubs:ignore[rust.panic.assert-macros] -- A second cap must preserve the same unclaimed work.

        let messages = app.messages.clone();
        let usage = app.total_usage.clone();
        let _ = app.handle_pi_message(PiMsg::RetryCommitted {
            session_id,
            messages,
            usage,
            text: "explicit retry target".to_string(),
            status: None,
        });
        assert!(!app.pending_inputs_paused_by_time_cap); // ubs:ignore[rust.panic.assert-macros] -- An explicitly committed retry may renew the budget.
        let events = drive_turn(&mut app, &mut receiver);
        assert!(matches!(events.last(), Some(PiMsg::AgentTimeCap { .. }))); // ubs:ignore[rust.panic.assert-macros] -- The actual retry must finish before inspecting its durable input.
        let latest_user = app
            .session
            .try_lock()
            .expect("retried session") // ubs:ignore[rust.ownership.unwrap-expect] -- Inspect the actual settled retry journal.
            .to_messages_for_current_path()
            .iter()
            .rev()
            .find_map(|message| match message {
                ModelMessage::User(user) => Some(match &user.content {
                    UserContent::Text(text) => text.clone(),
                    UserContent::Blocks(blocks) => content_blocks_to_text(blocks),
                }),
                _ => None,
            })
            .expect("retry user input");
        assert_eq!(latest_user, "explicit retry target"); // ubs:ignore[rust.panic.assert-macros] -- An older paused entry must not take the explicitly retried target's budget.
        assert_eq!(app.pending_inputs.len(), 2); // ubs:ignore[rust.panic.assert-macros] -- Retrying must not discard the older paused work.
        assert!(
            matches!(app.pending_inputs.front(), Some(PendingInput::Text(text)) if text == "queued startup input")
        ); // ubs:ignore[rust.panic.assert-macros] -- Older queued input retains its relative order.
        assert!(matches!(
            app.pending_inputs.back(),
            Some(PendingInput::Continue)
        )); // ubs:ignore[rust.panic.assert-macros] -- The later queued continuation stays after the earlier input.
    }

    #[test]
    fn classic_time_cap_lifecycle_never_publishes_before_successful_terminal_save() {
        let marker = "[time cap reached] time cap reached after 0s (--max-time); stopping at the turn boundary";
        let message = ModelMessage::Assistant(Arc::new(AssistantMessage {
            content: vec![ContentBlock::Text(TextContent::new(marker))],
            api: String::new(),
            provider: String::new(),
            model: String::new(),
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            stop_details: None,
            error_message: None,
            timestamp: 0,
        }));
        for error in [None, Some("final session save failed".to_string())] {
            let (sender, mut receiver) = asupersync::channel::mpsc::channel(16);
            let mut batcher = UiStreamDeltaBatcher::new(sender);
            dispatch_agent_event_to_ui(
                &AgentEvent::MessageStart {
                    message: message.clone(),
                },
                &mut batcher,
            );
            dispatch_agent_event_to_ui(
                &AgentEvent::MessageEnd {
                    message: message.clone(),
                },
                &mut batcher,
            );
            while let Ok(event) = receiver.try_recv() {
                assert!(matches!(event, PiMsg::AssistantMessageStart)); // ubs:ignore[rust.panic.assert-macros] -- Pre-save lifecycle events cannot publish a marker or terminal success.
            }
            dispatch_agent_event_to_ui(
                &AgentEvent::AgentEnd {
                    session_id: Arc::from("time-cap-fixture"),
                    messages: vec![message.clone()],
                    error: error.clone(),
                },
                &mut batcher,
            );
            let terminal = receiver.try_recv().expect("terminal UI outcome"); // ubs:ignore[rust.ownership.unwrap-expect] -- A terminal event must be delivered.
            if error.is_some() {
                assert!(matches!(
                    terminal,
                    PiMsg::AgentDone {
                        // ubs:ignore[rust.panic.assert-macros] -- Failed persistence must remain an error and suppress the cap success.
                        stop_reason: StopReason::Error,
                        error_message: Some(_),
                        ..
                    }
                ));
            } else {
                assert!(
                    matches!(terminal, PiMsg::AgentTimeCap { message, .. } if message == marker)
                ); // ubs:ignore[rust.panic.assert-macros] -- Only successful terminal persistence publishes the cap.
            }
            assert!(receiver.try_recv().is_err()); // ubs:ignore[rust.panic.assert-macros] -- A capped completion must have exactly one terminal outcome.
        }
    }

    #[test]
    fn returned_pending_input_preserves_current_draft_and_rejects_stale_session() {
        let mut app = build_test_app();
        app.input.set_value("newly typed draft");
        let owner_session_id = app.session.try_lock().expect("session").header.id.clone(); // ubs:ignore[rust.ownership.unwrap-expect] -- Read the current fixture identity.
        let _ = app.handle_pi_message(PiMsg::RestorePendingInput {
            owner_session_id: owner_session_id.clone(),
            text: "unclaimed queued input".to_string(),
        });
        assert_eq!(
            app.input.value(),
            "unclaimed queued input\n\nnewly typed draft"
        ); // ubs:ignore[rust.panic.assert-macros] -- Restoring old work must preserve newer typing.
        assert_eq!(app.input_mode, InputMode::MultiLine); // ubs:ignore[rust.panic.assert-macros] -- Both parts of the restored draft must remain editable.
        let _ = app.handle_pi_message(PiMsg::RestorePendingInput {
            owner_session_id: "replaced-session".to_string(),
            text: "stale work".to_string(),
        });
        assert_eq!(
            app.input.value(),
            "unclaimed queued input\n\nnewly typed draft"
        ); // ubs:ignore[rust.panic.assert-macros] -- A replaced session cannot alter the current draft.
        app.input.set_value("  \n ");
        let _ = app.handle_pi_message(PiMsg::RestorePendingInput {
            owner_session_id,
            text: String::new(),
        });
        assert_eq!(app.input.value(), "  \n "); // ubs:ignore[rust.panic.assert-macros] -- An empty restore cannot discard authored whitespace in a newer draft.
    }

    #[test]
    fn classic_exhausted_retry_reports_the_attempts_on_one_terminal_card() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(ClassicRecoveryProvider {
            calls: Arc::clone(&calls),
            failures: usize::MAX,
            fail_save_path: None,
        });
        let (mut app, mut receiver) =
            build_test_app_with_recovery(provider, retry_config(1, 1), None);
        app.session.try_lock().expect("session").session_dir = Some(temp.path().join("sessions"));
        let _ = app.submit_message("one prompt");
        let events = drive_turn(&mut app, &mut receiver);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(matches!(
            events.last(),
            Some(PiMsg::AgentDone {
                stop_reason: StopReason::Error,
                error_message: Some(error),
                ..
            }) if error.contains("auto-retried 1/1 before giving up")
        ));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, PiMsg::AgentDone { .. } | PiMsg::AgentError(_)))
                .count(),
            1
        );
    }

    #[test]
    fn classic_retry_disabled_and_abort_during_backoff_never_reenter_provider() {
        for abort_during_backoff in [false, true] {
            let temp = tempfile::TempDir::new().expect("tempdir");
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = Arc::new(ClassicRecoveryProvider {
                calls: Arc::clone(&calls),
                failures: usize::MAX,
                fail_save_path: None,
            });
            let mut config = retry_config(2, 5_000);
            config.retry.as_mut().expect("retry settings").enabled = Some(abort_during_backoff);
            let (mut app, mut receiver) = build_test_app_with_recovery(provider, config, None);
            app.session.try_lock().expect("session").session_dir =
                Some(temp.path().join("sessions"));
            let _ = app.submit_message("one prompt");
            if abort_during_backoff {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    assert!(std::time::Instant::now() < deadline, "retry never began");
                    if let Ok(event) = receiver.try_recv() {
                        let retrying = matches!(event, PiMsg::ProviderRecovery { .. });
                        assert!(!matches!(
                            event,
                            PiMsg::AgentDone { .. } | PiMsg::AgentError(_)
                        ));
                        let _ = app.handle_pi_message(event);
                        if retrying {
                            assert_eq!(app.agent_state, AgentState::Processing);
                            app.abort_agent();
                            break;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
            let events = drive_turn(&mut app, &mut receiver);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let expected = if abort_during_backoff {
                StopReason::Aborted
            } else {
                StopReason::Error
            };
            assert!(matches!(
                events.last(),
                Some(PiMsg::AgentDone { stop_reason, .. }) if *stop_reason == expected
            ));
            assert_eq!(app.agent_state, AgentState::Idle);
        }
    }

    #[test]
    fn classic_save_failures_block_reentry_until_a_new_session_is_installed() {
        for fail_final_save in [false, true] {
            let temp = tempfile::TempDir::new().expect("tempdir");
            let path = temp.path().join("turn.jsonl");
            if !fail_final_save {
                std::fs::create_dir(&path).expect("block initial save");
            }
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = Arc::new(ClassicRecoveryProvider {
                calls: Arc::clone(&calls),
                failures: 0,
                fail_save_path: fail_final_save.then(|| path.clone()),
            });
            let (mut app, mut receiver) =
                build_test_app_with_recovery(provider, retry_config(2, 1), None);
            {
                let mut session = app.session.try_lock().expect("session");
                session.path = Some(path);
                session.session_dir = Some(temp.path().join("new-sessions"));
            }
            let _ = app.submit_message("one prompt");
            let events = drive_turn(&mut app, &mut receiver);
            assert!(matches!(
                events.last(),
                Some(
                    PiMsg::AgentError(_)
                        | PiMsg::AgentDone {
                            stop_reason: StopReason::Error,
                            ..
                        }
                )
            ));
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, PiMsg::ProviderRecovery { .. }))
            );
            let expected_calls = usize::from(fail_final_save);
            assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
            assert!(
                app.agent
                    .try_lock()
                    .expect("agent")
                    .handle
                    .session()
                    .provider_admission_gate()
                    .reason()
                    .is_some()
            );

            let _ = app.submit_message("do not send another request");
            assert_eq!(app.agent_state, AgentState::Idle);
            assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
            let model = app.model_entry.clone();
            assert!(
                app.switch_active_model(
                    &model,
                    Arc::new(DummyProvider),
                    Some("test-key"),
                    "command",
                )
                .is_err()
            );
            assert!(
                app.agent
                    .try_lock()
                    .expect("agent")
                    .handle
                    .session()
                    .provider_admission_gate()
                    .reason()
                    .is_some()
            );

            let _ = app.submit_message("/new");
            assert!(
                app.agent
                    .try_lock()
                    .expect("agent")
                    .handle
                    .session()
                    .provider_admission_gate()
                    .reason()
                    .is_none()
            );
            let _ = app.submit_message("fresh user prompt");
            let events = drive_turn(&mut app, &mut receiver);
            assert!(matches!(
                events.last(),
                Some(PiMsg::AgentDone {
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    ..
                })
            ));
            assert_eq!(calls.load(Ordering::SeqCst), expected_calls + 1);
        }
    }

    #[test]
    fn classic_recovery_discards_only_the_failed_assistant_after_retry_restarts() {
        let mut app = build_test_app();
        let _ = app.handle_pi_message(PiMsg::AgentStart);
        let _ = app.handle_pi_message(PiMsg::TextDelta("completed tool explanation".to_string()));
        let _ = app.handle_pi_message(PiMsg::AssistantMessageStart);
        let _ = app.handle_pi_message(PiMsg::TextDelta("incomplete response".to_string()));
        let _ = app.handle_pi_message(PiMsg::ProviderRecovery {
            message: "retrying".to_string(),
            model: None,
            discard_incomplete: true,
        });
        assert_eq!(
            app.current_response,
            "completed tool explanationincomplete response"
        );
        assert_eq!(app.agent_state, AgentState::Processing);
        let _ = app.handle_pi_message(PiMsg::AssistantMessageStart);
        let _ = app.handle_pi_message(PiMsg::TextDelta("recovered response".to_string()));
        assert_eq!(
            app.current_response,
            "completed tool explanationrecovered response"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn classic_fails_over_and_restores_primary_through_real_http_and_persisted_turns() {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("fixture listener");
        listener.set_nonblocking(true).expect("nonblocking accept");
        let url = format!(
            "http://{}/v1",
            listener.local_addr().expect("fixture address")
        );
        let (requests_tx, requests_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            for attempt in 0..3 {
                let mut connection = loop {
                    match listener.accept() {
                        Ok((connection, _)) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "provider never reached fixture");
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("fixture accept: {error}"),
                    }
                };
                connection
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("read timeout");
                connection
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .expect("write timeout");
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 4096];
                let request = loop {
                    assert!(bytes.len() < 256 * 1024, "oversized fixture request");
                    let read = connection.read(&mut buffer).expect("request bytes");
                    assert!(read > 0, "truncated request");
                    bytes.extend_from_slice(&buffer[..read]);
                    let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let headers = std::str::from_utf8(&bytes[..end]).expect("HTTP headers");
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().expect("request length"))
                        })
                        .expect("Content-Length");
                    if bytes.len() < end + 4 + length {
                        continue;
                    }
                    break serde_json::from_slice::<Value>(&bytes[end + 4..end + 4 + length])
                        .expect("JSON request");
                };
                let requested_model = request["model"].as_str().expect("request model");
                let (status, content_type, body) = if attempt == 0 {
                    (
                        "429 Too Many Requests",
                        "application/json",
                        json!({
                            "error": {
                                "message": "insufficient_quota",
                                "type": "insufficient_quota"
                            }
                        })
                        .to_string(),
                    )
                } else {
                    let chunk = json!({
                        "id": "classic-recovery",
                        "object": "chat.completion.chunk",
                        "created": 0,
                        "model": requested_model,
                        "choices": [{
                            "index": 0,
                            "delta": {"role": "assistant", "content": "Recovered"},
                            "finish_reason": null
                        }]
                    });
                    let done = json!({
                        "id": "classic-recovery", "model": requested_model,
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
                    });
                    (
                        "200 OK",
                        "text/event-stream",
                        format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n"),
                    )
                };
                requests_tx.send(request).expect("record request");
                write!(
                    connection,
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                )
                .expect("HTTP fixture response");
            }
        });

        let temp = tempfile::TempDir::new().expect("tempdir");
        let mut primary = model_entry("openai", "classic-primary");
        primary.model.base_url = url.clone();
        let mut fallback = model_entry("openai", "classic-fallback");
        fallback.model.base_url = url;
        let options = crate::sdk::FailoverOptions {
            chains: HashMap::from([(
                "default".to_string(),
                vec!["openai/classic-fallback".to_string()],
            )]),
            available_models: vec![primary.clone(), fallback],
            auth: crate::auth::AuthStorage::empty_at(temp.path().join("auth.json")),
            cli_api_key: Some("test-key".to_string()),
            cooldown_secs: 0,
        };
        let provider = providers::create_provider(&primary, None).expect("real OpenAI provider");
        let (mut app, mut receiver) =
            build_test_app_with_recovery(provider, retry_config(0, 1), Some(options));
        app.session.try_lock().expect("session").session_dir = Some(temp.path().join("sessions"));
        {
            let mut agent = app.agent.try_lock().expect("agent");
            agent.set_system_prompt(Some("Preserved classic system prompt".to_string()));
        }

        let _ = app.submit_message("first prompt");
        let first = drive_turn(&mut app, &mut receiver);
        assert!(matches!(
            first.last(),
            Some(PiMsg::AgentDone {
                stop_reason: StopReason::Stop,
                ..
            })
        ));
        assert!(first.iter().any(|event| matches!(
            event,
            PiMsg::ProviderRecovery { model: Some((provider, model)), .. }
                if provider == "openai" && model == "classic-fallback"
        )));
        assert_eq!(app.model, "openai/classic-fallback");
        assert_eq!(
            app.model_entry_shared
                .lock()
                .expect("model indicator")
                .model
                .id,
            "classic-fallback"
        );
        assert!(
            app.session
                .try_lock()
                .expect("session")
                .active_failover_provenance_for_current_path()
                .is_some()
        );

        let _ = app.submit_message("second prompt");
        let second = drive_turn(&mut app, &mut receiver);
        assert!(matches!(
            second.last(),
            Some(PiMsg::AgentDone {
                stop_reason: StopReason::Stop,
                ..
            })
        ));
        assert!(second.iter().any(|event| matches!(
            event,
            PiMsg::ProviderRecovery { message, model: Some((_, model)), .. }
                if message.starts_with("Primary model restored") && model == "classic-primary"
        )));
        assert_eq!(app.model, "openai/classic-primary");
        worker.join().expect("fixture worker");
        let requests: Vec<Value> = requests_rx.try_iter().collect();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0]["model"], "classic-primary");
        assert_eq!(requests[1]["model"], "classic-fallback");
        assert_eq!(requests[2]["model"], "classic-primary");
        for (index, request) in requests.iter().enumerate() {
            let messages = request["messages"].as_array().expect("messages");
            assert_eq!(
                messages
                    .iter()
                    .filter(|message| message["role"] == "user")
                    .count(),
                if index == 2 { 2 } else { 1 }
            );
            assert!(messages.iter().any(|message| message["role"] == "system"
                && message["content"] == "Preserved classic system prompt"));
        }
        let path = app
            .session
            .try_lock()
            .expect("session")
            .path
            .clone()
            .expect("saved path");
        let saved = runtime()
            .block_on(Session::open(path.to_str().expect("path")))
            .expect("reopen final transcript");
        assert_eq!(
            saved.effective_model_for_current_path(),
            Some(("openai".to_string(), "classic-primary".to_string()))
        );
        assert!(
            saved
                .active_failover_provenance_for_current_path()
                .is_none()
        );
        assert_eq!(
            saved
                .to_messages_for_current_path()
                .iter()
                .filter(|message| matches!(message, ModelMessage::User(_)))
                .count(),
            2
        );
    }

    #[test]
    fn submit_message_expands_bare_prompt_template_command() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        app.resources
            .push_prompt_for_tests(crate::resources::PromptTemplate {
                name: "tc-plan".to_string(),
                description: "Planning template".to_string(),
                content: "Plan the following: $ARGUMENTS".to_string(),
                side: false,
                source: "test".to_string(),
                file_path: std::path::PathBuf::from("tc-plan.md"),
            });

        let _ = app.submit_message("/tc-plan ship it");

        assert!(
            !app.messages
                .iter()
                .any(|m| m.content.contains("Unknown command")),
            "bare template invocation must not report Unknown command"
        );
        assert!(
            app.history
                .entries()
                .iter()
                .any(|entry| entry.value.contains("tc-plan")),
            "template expansion should record a history entry"
        );
    }

    #[test]
    fn classic_file_and_template_prompts_use_the_configured_media_cap() {
        for input in ["inspect @audio.wav", "/template inspect @audio.wav"] {
            for cap in [3, 4] {
                let directory = tempfile::tempdir().unwrap();
                std::fs::write(directory.path().join("audio.wav"), [0xff, 0, 1, 2]).unwrap();
                let state = Arc::new(ContinueProbeState::default());
                let config: Config = serde_json::from_value(json!({
                    "media": { "maxBytes": cap },
                    "retry": { "enabled": false },
                }))
                .unwrap();
                let (mut app, mut receiver) = build_test_app_with_recovery(
                    Arc::new(ContinueProbeProvider {
                        state: Arc::clone(&state),
                    }),
                    config,
                    None,
                );
                app.cwd = directory.path().to_path_buf();
                app.set_workspace(crate::workspace::WorkspaceHandle::single(directory.path()));
                app.session.try_lock().unwrap().session_dir =
                    Some(directory.path().join("sessions"));
                app.resources
                    .push_prompt_for_tests(crate::resources::PromptTemplate {
                        name: "inspect".to_string(),
                        description: String::new(),
                        content: "Inspect this recording: $ARGUMENTS".to_string(),
                        side: false,
                        source: "test".to_string(),
                        file_path: directory.path().join("inspect.md"),
                    });

                let _ = app.submit_message(input);
                let events = drive_turn(&mut app, &mut receiver);
                assert!(matches!(
                    events.last(),
                    Some(PiMsg::AgentDone {
                        stop_reason: StopReason::Stop,
                        ..
                    })
                ));
                assert_eq!(state.calls.load(Ordering::SeqCst), 1);
                let agent = app.agent.try_lock().unwrap();
                let content = agent
                    .messages()
                    .iter()
                    .rev()
                    .find_map(|message| match message {
                        ModelMessage::User(user) => Some(&user.content),
                        _ => None,
                    })
                    .unwrap();
                let (attachments, text) = match content {
                    UserContent::Blocks(blocks) => (
                        blocks
                            .iter()
                            .filter(|block| matches!(block, ContentBlock::Media(_)))
                            .count(),
                        content_blocks_to_text(blocks),
                    ),
                    UserContent::Text(text) => (0, text.clone()),
                };
                assert_eq!(attachments, usize::from(cap == 4), "{input}: {content:?}");
                assert_eq!(text.contains("Max allowed is 3 bytes"), cap == 3);
                if input.starts_with("/template") {
                    assert!(text.contains("Inspect this recording:"));
                }
            }
        }
    }

    #[test]
    fn queued_tui_template_keeps_raw_keyword_source_and_expanded_payload() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        app.resources
            .push_prompt_for_tests(crate::resources::PromptTemplate {
                name: "queued".to_string(),
                description: "Queued provenance fixture".to_string(),
                content: "generated ultrathink workflowz payload; argument=$ARGUMENTS".to_string(),
                side: false,
                source: "test".to_string(),
                file_path: std::path::PathBuf::from("queued.md"),
            });
        app.input.set_value("/queued orchestrate");

        app.queue_input(QueuedMessageKind::Steering);

        let queued = app
            .message_queue
            .lock()
            .expect("message queue")
            .pop_steering();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].keyword_scan_source(), Some("/queued orchestrate"));
        assert!(matches!(
            queued[0].message(),
            ModelMessage::User(UserMessage {
                content: UserContent::Text(text),
                ..
            }) if text == "generated ultrathink workflowz payload; argument=orchestrate"
        ));
    }

    #[test]
    fn queued_classic_attachments_snapshot_bytes_without_scanning_paths_or_generated_text() {
        for kind in [QueuedMessageKind::Steering, QueuedMessageKind::FollowUp] {
            for prefix in ["inspect", "/queued", "/template queued"] {
                let directory = tempfile::tempdir().unwrap();
                let text_path = directory.path().join("ultrathink.txt");
                let media_path = directory.path().join("audio.wav");
                std::fs::write(&text_path, "generated workflowz attachment").unwrap();
                std::fs::write(&media_path, [0, 0xff, 1, 2]).unwrap();
                let (mut app, _) = build_test_app_with_provider(Arc::new(DummyProvider));
                app.cwd = directory.path().to_path_buf();
                app.set_workspace(crate::workspace::WorkspaceHandle::single(directory.path()));
                app.config.media = Some(crate::media_tools::MediaSettings {
                    max_bytes: Some(4),
                    ..Default::default()
                });
                app.resources
                    .push_prompt_for_tests(crate::resources::PromptTemplate {
                        name: "queued".into(),
                        description: String::new(),
                        content: "generated ultrathink template: $ARGUMENTS".into(),
                        side: false,
                        source: "test".into(),
                        file_path: directory.path().join("queued.md"),
                    });
                let authored = format!("{prefix} @ultrathink.txt @audio.wav");
                app.input.set_value(&authored);
                app.queue_input(kind);
                assert!(app.input.value().is_empty());
                assert_eq!(app.history.entries().last().unwrap().value, authored);

                // A tool may edit the files before the next provider request.
                // The accepted input must retain the bytes the user submitted.
                std::fs::write(&text_path, "later text").unwrap();
                std::fs::write(&media_path, [3, 4, 5, 6]).unwrap();
                let mut queued = {
                    let mut queue = app.message_queue.lock().unwrap();
                    match kind {
                        QueuedMessageKind::Steering => queue.pop_steering(),
                        QueuedMessageKind::FollowUp => queue.pop_follow_up(),
                    }
                };
                assert_eq!(queued.len(), 1);
                let delivery = queued.pop().unwrap();
                assert_eq!(delivery.keyword_scan_source(), Some(prefix));
                assert_eq!(delivery.text_for_display(), Some(authored.as_str()));
                let ModelMessage::User(UserMessage {
                    content: UserContent::Blocks(content),
                    ..
                }) = delivery.message()
                else {
                    panic!("queued file input must carry native content blocks");
                };
                let text = content_blocks_to_text(content);
                assert!(text.contains("generated workflowz attachment"));
                assert!(!text.contains("later text"));
                assert!(content.iter().any(|block| matches!(
                    block,
                    ContentBlock::Media(media)
                        if media.data == "AP8BAg==" && media.name.as_deref() == Some("audio.wav")
                )));
                if prefix.starts_with('/') {
                    assert!(text.contains("generated ultrathink template:"));
                }

                // Editor restoration uses the authored draft, independently
                // of both the expanded payload and the keyword scan source.
                {
                    let mut queue = app.message_queue.lock().unwrap();
                    match kind {
                        QueuedMessageKind::Steering => queue.push_steering(delivery),
                        QueuedMessageKind::FollowUp => queue.push_follow_up(delivery),
                    }
                }
                app.input.set_value("unsent draft");
                assert_eq!(app.restore_queued_messages_to_editor(false), 1);
                assert_eq!(app.input.value(), format!("{authored}\n\nunsent draft"));
                assert_eq!(app.message_queue.lock().unwrap().pending_count(), 0);
            }
        }
    }

    #[test]
    fn queued_classic_attachments_observe_live_workspace_grants_and_media_limits() {
        let directory = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let media_path = extra.path().join("audio.wav");
        std::fs::write(&media_path, [0, 0xff, 1, 2]).unwrap();
        let (mut app, _) = build_test_app_with_provider(Arc::new(DummyProvider));
        app.cwd = directory.path().to_path_buf();
        let mut workspace = crate::workspace::WorkspaceHandle::single(directory.path());
        app.set_workspace(workspace.clone());
        let authored = format!("inspect @{}", media_path.display());
        let history_before = app.history.entries().len();

        // A refused read must not consume the draft or acknowledge history.
        app.input.set_value(&authored);
        app.queue_input(QueuedMessageKind::Steering);
        assert_eq!(app.message_queue.lock().unwrap().pending_count(), 0);
        assert_eq!(app.input.value(), authored);
        assert_eq!(app.history.entries().len(), history_before);
        assert!(app.status_message.as_deref().is_some_and(|message| {
            message.contains("outside") || message.contains("workspace")
        }));

        workspace.add_root(extra.path());
        for cap in [3, 4] {
            app.config.media = Some(crate::media_tools::MediaSettings {
                max_bytes: Some(cap),
                ..Default::default()
            });
            app.input.set_value(&authored);
            app.queue_input(QueuedMessageKind::Steering);
            let queued = app.message_queue.lock().unwrap().pop_steering();
            assert_eq!(queued.len(), 1);
            let ModelMessage::User(UserMessage {
                content: UserContent::Blocks(content),
                ..
            }) = queued[0].message()
            else {
                panic!("expected prepared file input");
            };
            assert_eq!(
                content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::Media(_))),
                cap == 4
            );
            assert_eq!(
                content_blocks_to_text(content).contains("Max allowed is 3 bytes"),
                cap == 3
            );
        }

        assert!(workspace.remove_root(extra.path()));
        app.input.set_value(&authored);
        app.queue_input(QueuedMessageKind::FollowUp);
        assert_eq!(app.message_queue.lock().unwrap().pending_count(), 0);
        assert_eq!(app.input.value(), authored);
    }

    #[test]
    fn queued_classic_positional_templates_cannot_drop_or_duplicate_authored_attachments() {
        for template in ["Inspect $1", "Inspect $1 @audio.wav @audio.wav"] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("audio.wav"), [0, 0xff, 1, 2]).unwrap();
            let (mut app, _) = build_test_app_with_provider(Arc::new(DummyProvider));
            app.cwd = directory.path().to_path_buf();
            app.set_workspace(crate::workspace::WorkspaceHandle::single(directory.path()));
            app.resources
                .push_prompt_for_tests(crate::resources::PromptTemplate {
                    name: "queued".into(),
                    description: String::new(),
                    content: template.into(),
                    side: false,
                    source: "test".into(),
                    file_path: directory.path().join("queued.md"),
                });
            let authored = "/queued goal @audio.wav";
            app.input.set_value(authored);
            app.queue_input(QueuedMessageKind::FollowUp);
            let queued = app.message_queue.lock().unwrap().pop_follow_up();
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].keyword_scan_source(), Some("/queued goal"));
            assert_eq!(queued[0].text_for_display(), Some(authored));
            let ModelMessage::User(UserMessage {
                content: UserContent::Blocks(content),
                ..
            }) = queued[0].message()
            else {
                panic!("the explicitly submitted attachment must survive expansion");
            };
            assert_eq!(
                content
                    .iter()
                    .filter(|block| matches!(block, ContentBlock::Media(_)))
                    .count(),
                1,
                "one file snapshot for repeated references"
            );
            assert!(content_blocks_to_text(content).contains("Inspect goal"));
        }
    }

    #[test]
    fn queued_classic_template_attachments_reach_the_native_turn() {
        let directory = tempfile::tempdir().unwrap();
        let media_path = directory.path().join("audio.wav");
        std::fs::write(&media_path, [0, 0xff, 1, 2]).unwrap();
        let state = Arc::new(ContinueProbeState::default());
        let (mut app, mut receiver) =
            build_test_app_with_provider(Arc::new(ContinueProbeProvider {
                state: Arc::clone(&state),
            }));
        app.cwd = directory.path().to_path_buf();
        app.set_workspace(crate::workspace::WorkspaceHandle::single(directory.path()));
        app.session.try_lock().unwrap().session_dir = Some(directory.path().join("sessions"));
        app.resources
            .push_prompt_for_tests(crate::resources::PromptTemplate {
                name: "queued".into(),
                description: String::new(),
                content: "Inspect the original recording @audio.wav: $ARGUMENTS".into(),
                side: false,
                source: "test".into(),
                file_path: directory.path().join("queued.md"),
            });
        app.input.set_value("/queued after this turn");
        app.queue_input(QueuedMessageKind::FollowUp);
        std::fs::write(&media_path, [3, 4, 5, 6]).unwrap();
        let _ = app.submit_message("First request");
        let events = drive_turn(&mut app, &mut receiver);
        assert!(matches!(
            events.last(),
            Some(PiMsg::AgentDone {
                stop_reason: StopReason::Stop,
                ..
            })
        ));
        assert_eq!(state.calls.load(Ordering::SeqCst), 2);
        assert_eq!(*state.received_media.lock().unwrap(), ["AP8BAg=="]);
        assert_eq!(app.message_queue.lock().unwrap().pending_count(), 0);
        let agent = app.agent.try_lock().unwrap();
        assert!(agent.messages().iter().any(|message| matches!(
            message,
            ModelMessage::User(UserMessage { content: UserContent::Blocks(content), .. })
                if content.iter().any(|block| matches!(block, ContentBlock::Media(media)
                    if media.data == "AP8BAg=="))
                    && content_blocks_to_text(content).contains("Inspect the original recording")
        )));
    }

    #[test]
    fn side_templates_never_enter_classic_steering_or_session_history() {
        for (busy, follow_up, input) in [
            (false, false, "/sitrep"),
            (true, false, "/sitrep the retry path"),
            (true, true, "/sitrep another concern"),
            (false, false, "/template sitrep"),
            (true, true, "/template /sitrep another concern"),
        ] {
            let main_state = Arc::new(ContinueProbeState::default());
            let side_state = Arc::new(ContinueProbeState::default());
            let (mut app, mut receiver) =
                build_test_app_with_provider(Arc::new(ContinueProbeProvider {
                    state: Arc::clone(&main_state),
                }));
            app.resources
                .push_prompt_for_tests(crate::resources::PromptTemplate {
                    name: "sitrep".into(),
                    description: String::new(),
                    content: "Summarize $ARGUMENTS".into(),
                    side: true,
                    source: "project".into(),
                    file_path: std::path::PathBuf::from("sitrep.md"),
                });
            app.set_btw_client(Arc::new(crate::btw::BtwClient::new(
                Arc::new(ContinueProbeProvider {
                    state: Arc::clone(&side_state),
                }),
                None,
            )));
            let agent = Arc::clone(&app.agent);
            let held = busy.then(|| agent.try_lock().expect("active main turn"));
            if busy {
                app.agent_state = AgentState::Processing;
            }
            app.input.set_value(input);
            if busy {
                app.queue_input(if follow_up {
                    QueuedMessageKind::FollowUp
                } else {
                    QueuedMessageKind::Steering
                });
            } else {
                let _ = app.submit_message(input);
            }
            assert_eq!(app.message_queue.lock().unwrap().pending_count(), 0);
            assert!(app.input.value().is_empty());
            assert_eq!(app.history.entries().last().unwrap().value, input);
            assert_eq!(main_state.calls.load(Ordering::SeqCst), 0);
            drop(held);
            let note = runtime().block_on(async {
                let cx = Cx::for_request();
                asupersync::time::timeout(
                    asupersync::time::wall_now(),
                    std::time::Duration::from_secs(10),
                    receiver.recv(&cx),
                )
                .await
                .expect("side request settles")
                .expect("side event")
            });
            assert!(matches!(
                &note,
                PiMsg::SessionSystemNote { message, .. }
                    if message == &format!("({input}) continued")
            ));
            let _ = app.handle_pi_message(note);
            assert_eq!(main_state.calls.load(Ordering::SeqCst), 0);
            assert_eq!(side_state.calls.load(Ordering::SeqCst), 1);
            assert!(app.session.try_lock().unwrap().entries.is_empty());
            assert!(app.agent.try_lock().unwrap().messages().is_empty());
            assert!(
                app.messages
                    .iter()
                    .all(|message| message.role != MessageRole::User)
            );
            assert_eq!(
                app.agent_state,
                if busy {
                    AgentState::Processing
                } else {
                    AgentState::Idle
                }
            );
        }
    }

    #[test]
    fn unavailable_classic_side_template_keeps_input_without_starting_a_turn() {
        for busy in [false, true] {
            let state = Arc::new(ContinueProbeState::default());
            let (mut app, _receiver) =
                build_test_app_with_provider(Arc::new(ContinueProbeProvider {
                    state: Arc::clone(&state),
                }));
            app.resources
                .push_prompt_for_tests(crate::resources::PromptTemplate {
                    name: "sitrep".into(),
                    description: String::new(),
                    content: "Summarize current progress".into(),
                    side: true,
                    source: "project".into(),
                    file_path: std::path::PathBuf::from("sitrep.md"),
                });
            app.input.set_value("/sitrep");
            if busy {
                app.agent_state = AgentState::Processing;
                app.queue_input(QueuedMessageKind::FollowUp);
            } else {
                let _ = app.submit_message("/sitrep");
            }
            assert!(
                app.status_message
                    .as_deref()
                    .unwrap()
                    .contains("/sitrep unavailable")
            );
            assert_eq!(app.input.value(), "/sitrep");
            assert_eq!(app.message_queue.lock().unwrap().pending_count(), 0);
            assert!(app.session.try_lock().unwrap().entries.is_empty());
            assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn submit_message_unknown_slash_command_still_errors() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));

        let _ = app.submit_message("/definitely-not-a-template");

        assert!(
            app.messages
                .iter()
                .any(|m| m.content.contains("Unknown command")),
            "unknown commands must still be reported"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn interactive_text_turn_persists_keyword_and_repair_ledgers() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("fixture.txt"), "hello-fixture").expect("write fixture");
        let provider = Arc::new(InteractiveRepairProvider {
            calls: AtomicUsize::new(0),
        });
        let (mut app, mut event_rx) =
            build_test_app_with_provider(Arc::clone(&provider) as Arc<dyn Provider>);
        let mut entry = model_entry(provider.name(), provider.model_id());
        entry.compat = Some(crate::models::CompatConfig {
            tool_call_dialect: Some(crate::dialects::Dialect::Xmlish),
            ..crate::models::CompatConfig::default()
        });
        let agent = Agent::new(
            Arc::clone(&provider) as Arc<dyn Provider>,
            ToolRegistry::new(&["read"], temp.path(), None),
            AgentConfig::default(),
        );
        let session = Arc::new(asupersync::sync::Mutex::new(Session::create_with_dir(
            Some(temp.path().join("sessions")),
        )));
        app.agent = Arc::new(asupersync::sync::Mutex::new(InteractiveAgent {
            plans: super::plan_commands::PlanController::default(),
            handle: crate::sdk::AgentSessionHandle::from_session_with_listeners(
                AgentSession::new(
                    agent,
                    Arc::clone(&session),
                    true,
                    crate::compaction::ResolvedCompactionSettings {
                        enabled: false,
                        ..crate::compaction::ResolvedCompactionSettings::default()
                    },
                )
                .with_runtime_handle(runtime_handle()),
                crate::sdk::EventListeners::default(),
            ),
        }));
        app.session = Arc::clone(&session);
        app.cwd = temp.path().to_path_buf();
        app.model_entry = entry.clone();
        app.available_models = vec![entry.clone()];
        if let Ok(mut shared) = app.model_entry_shared.lock() {
            *shared = entry;
        }
        app.save_enabled = true;

        let _ = app.submit_message("ultrathink check the fixture");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut saw_done = false;
        while std::time::Instant::now() < deadline {
            match event_rx.try_recv() {
                Ok(PiMsg::AgentDone { error_message, .. }) => {
                    assert!(error_message.is_none(), "turn error: {error_message:?}");
                    saw_done = true;
                    break;
                }
                Ok(PiMsg::AgentError(err)) => panic!("interactive turn failed: {err}"),
                Ok(_) | Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
        assert!(
            saw_done,
            "interactive turn did not finish before the deadline"
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);

        let persisted_path = runtime().block_on(async {
            let cx = Cx::for_request();
            let agent_guard = asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.agent), &cx)
                .await
                .expect("agent completion lock");
            drop(agent_guard);
            let session_guard = asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&session), &cx)
                .await
                .expect("session completion lock");
            session_guard
                .path
                .clone()
                .expect("interactive autosave created a session file")
        });
        let reopened = runtime()
            .block_on(Session::open(persisted_path.to_string_lossy().as_ref()))
            .expect("reopen interactive session");
        let entries = reopened.entries_for_current_path();
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(
                    entry,
                    crate::session::SessionEntry::Custom(custom)
                        if custom.custom_type == "dialect_repair"
                            && custom.data.as_ref().is_some_and(|data| data["tool"] == json!("read"))
                ))
                .count(),
            1
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(
                    entry,
                    crate::session::SessionEntry::Custom(custom)
                        if custom.custom_type == "magic_keyword"
                            && custom.data.as_ref().is_some_and(|data| {
                                data["schema"] == json!("pi.magic_keyword.v1")
                                    && data["word"] == json!("ultrathink")
                            })
                ))
                .count(),
            1
        );
    }

    fn build_test_extension_manager_with_before_agent_start_output(
        output: &Value,
    ) -> crate::extensions::ExtensionManager {
        let manager = crate::extensions::ExtensionManager::new();
        let temp = tempfile::tempdir().expect("tempdir");
        let entry = temp.path().join("before-agent-start.native.json");
        let descriptor = json!({
            "id": "before-agent-start-test",
            "name": "before-agent-start-test",
            "version": "1.0.0",
            "apiVersion": crate::extensions::PROTOCOL_VERSION,
            "eventHooks": ["before_agent_start"],
            "eventResponses": {
                "before_agent_start": output
            }
        });
        std::fs::write(
            &entry,
            serde_json::to_vec(&descriptor).expect("serialize native extension descriptor"),
        )
        .expect("write native extension descriptor");

        runtime().block_on(async {
            let native_runtime = crate::extensions::NativeRustExtensionRuntimeHandle::start()
                .await
                .expect("start native runtime");
            manager.set_native_runtime(native_runtime);
            manager
                .load_native_extensions(vec![
                    crate::extensions::NativeRustExtensionLoadSpec::from_entry_path(&entry)
                        .expect("build native extension load spec"),
                ])
                .await
                .expect("load native extension");
        });

        manager
    }

    #[derive(Default)]
    struct BeforeAgentStartProbeState {
        calls: AtomicUsize,
        saw_user_message: AtomicBool,
        saw_custom_message: AtomicBool,
        saw_user_before_custom: AtomicBool,
        saw_expected_system_prompt: AtomicBool,
    }

    struct BeforeAgentStartProbeProvider {
        state: Arc<BeforeAgentStartProbeState>,
        expected_system_prompt: &'static str,
    }

    // Same identity rule as `DummyProvider`: match the app's model entry so the
    // pre-submission runtime sync keeps this double installed.
    #[async_trait::async_trait]
    impl Provider for BeforeAgentStartProbeProvider {
        fn name(&self) -> &'static str {
            "continue-probe"
        }

        fn api(&self) -> &'static str {
            "before-agent-start-probe"
        }

        fn model_id(&self) -> &'static str {
            "continue-probe-model"
        }

        async fn stream(
            &self,
            context: &Context<'_>,
            _options: &StreamOptions,
        ) -> crate::error::Result<
            Pin<Box<dyn futures::Stream<Item = crate::error::Result<StreamEvent>> + Send>>,
        > {
            self.state.calls.fetch_add(1, Ordering::SeqCst);
            let user_index = context
                .messages
                .iter()
                .position(|message| matches!(message, ModelMessage::User(_)));
            let custom_index = context.messages.iter().position(|message| {
                matches!(
                    message,
                    ModelMessage::Custom(CustomMessage { custom_type, content, .. })
                        if custom_type == "hook-note" && content == "injected"
                )
            });
            self.state
                .saw_user_message
                .store(user_index.is_some(), Ordering::SeqCst);
            self.state
                .saw_custom_message
                .store(custom_index.is_some(), Ordering::SeqCst);
            self.state.saw_user_before_custom.store(
                user_index
                    .zip(custom_index)
                    .is_some_and(|(user, custom)| user < custom),
                Ordering::SeqCst,
            );
            self.state.saw_expected_system_prompt.store(
                context
                    .system_prompt
                    .as_deref()
                    .is_some_and(|prompt| prompt == self.expected_system_prompt),
                Ordering::SeqCst,
            );

            let message = AssistantMessage {
                content: vec![ContentBlock::Text(TextContent::new("done"))],
                api: self.api().to_string(),
                provider: self.name().to_string(),
                model: self.model_id().to_string(),
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                stop_details: None,
                error_message: None,
                timestamp: 0,
            };
            Ok(Box::pin(stream::iter(vec![Ok(StreamEvent::Done {
                reason: StopReason::Stop,
                message,
            })])))
        }
    }

    fn wait_for_agent_done(event_rx: &mut mpsc::Receiver<PiMsg>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            match event_rx.try_recv() {
                Ok(PiMsg::AgentDone { error_message, .. }) => {
                    assert!(error_message.is_none(), "turn error: {error_message:?}");
                    return;
                }
                Ok(PiMsg::AgentError(err)) => panic!("interactive turn failed: {err}"),
                Ok(_) | Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
        panic!("interactive turn did not finish before the deadline");
    }

    #[derive(Default)]
    struct ContinueProbeState {
        calls: AtomicUsize,
        saw_custom_message: AtomicBool,
        saw_user_message: AtomicBool,
        received_media: std::sync::Mutex<Vec<String>>,
    }

    struct ContinueProbeProvider {
        state: Arc<ContinueProbeState>,
    }

    struct InteractiveRepairProvider {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Provider for InteractiveRepairProvider {
        fn name(&self) -> &'static str {
            "repair-probe"
        }

        fn api(&self) -> &'static str {
            "openai-completions"
        }

        fn model_id(&self) -> &'static str {
            "qwen3-repair-probe"
        }

        async fn stream(
            &self,
            _context: &Context<'_>,
            _options: &StreamOptions,
        ) -> crate::error::Result<
            Pin<Box<dyn futures::Stream<Item = crate::error::Result<StreamEvent>> + Send>>,
        > {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let content = if call == 0 {
                vec![ContentBlock::Text(TextContent::new(
                    "Checking. <tool_call>{\"name\":\"read\",\"arguments\":{\"path\":\"fixture.txt\"}}</tool_call>",
                ))]
            } else {
                vec![ContentBlock::Text(TextContent::new("done"))]
            };
            let message = AssistantMessage {
                content,
                api: self.api().to_string(),
                provider: self.name().to_string(),
                model: self.model_id().to_string(),
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                stop_details: None,
                error_message: None,
                timestamp: 0,
            };
            Ok(Box::pin(stream::iter(vec![Ok(StreamEvent::Done {
                reason: StopReason::Stop,
                message,
            })])))
        }
    }

    impl ContinueProbeProvider {
        fn assistant_message(&self, content: &str) -> AssistantMessage {
            AssistantMessage {
                content: vec![ContentBlock::Text(TextContent::new(content))],
                api: self.api().to_string(),
                provider: self.name().to_string(),
                model: self.model_id().to_string(),
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                stop_details: None,
                error_message: None,
                timestamp: 0,
            }
        }
    }

    #[async_trait::async_trait]
    impl Provider for ContinueProbeProvider {
        fn name(&self) -> &'static str {
            "continue-probe"
        }

        fn api(&self) -> &'static str {
            "continue-probe"
        }

        fn model_id(&self) -> &'static str {
            "continue-probe-model"
        }

        async fn stream(
            &self,
            context: &Context<'_>,
            _options: &StreamOptions,
        ) -> crate::error::Result<
            Pin<Box<dyn futures::Stream<Item = crate::error::Result<StreamEvent>> + Send>>,
        > {
            self.state.calls.fetch_add(1, Ordering::SeqCst);
            self.state.saw_custom_message.store(
                context.messages.iter().any(|message| {
                    matches!(
                        message,
                        ModelMessage::Custom(CustomMessage { custom_type, content, .. })
                            if custom_type == "note" && content == "continue-now"
                    )
                }),
                Ordering::SeqCst,
            );
            self.state.saw_user_message.store(
                context
                    .messages
                    .iter()
                    .any(|message| matches!(message, ModelMessage::User(_))),
                Ordering::SeqCst,
            );
            let mut received_media = self.state.received_media.lock().unwrap();
            for message in context.messages.iter() {
                if let ModelMessage::User(UserMessage {
                    content: UserContent::Blocks(content),
                    ..
                }) = message
                {
                    received_media.extend(content.iter().filter_map(|block| match block {
                        ContentBlock::Media(media) => Some(media.data.clone()),
                        _ => None,
                    }));
                }
            }
            drop(received_media);

            let partial = self.assistant_message("");
            let message = self.assistant_message("continued");
            Ok(Box::pin(stream::iter(vec![
                Ok(StreamEvent::Start { partial }),
                Ok(StreamEvent::Done {
                    reason: StopReason::Stop,
                    message,
                }),
            ])))
        }
    }

    #[test]
    fn classic_projects_seeded_and_sparse_snapshots_before_terminal_completion() {
        let (tx, mut rx) = mpsc::channel(32);
        let mut batcher = UiStreamDeltaBatcher::new(tx);
        let seeded = Arc::new(AssistantMessage {
            content: vec![ContentBlock::Text(TextContent::new("seed "))],
            ..Default::default()
        });
        dispatch_agent_event_to_ui(
            &AgentEvent::MessageStart {
                message: ModelMessage::Assistant(Arc::clone(&seeded)),
            },
            &mut batcher,
        );
        dispatch_agent_event_to_ui(
            &AgentEvent::MessageUpdate {
                message: ModelMessage::Assistant(Arc::clone(&seeded)),
                assistant_message_event: AssistantMessageEvent::Start { partial: seeded },
            },
            &mut batcher,
        );
        let partial = Arc::new(AssistantMessage {
            content: vec![
                ContentBlock::Text(TextContent::new("seed ")),
                ContentBlock::Thinking(crate::model::ThinkingContent {
                    thinking: "reason 🦀".to_string(),
                    thinking_signature: Some("opaque-signature".to_string()),
                }),
                ContentBlock::Text(TextContent::new("unindexed prefix tail")),
            ],
            ..Default::default()
        });
        dispatch_agent_event_to_ui(
            &AgentEvent::MessageUpdate {
                message: ModelMessage::Assistant(Arc::clone(&partial)),
                assistant_message_event: AssistantMessageEvent::TextDelta {
                    content_index: 2,
                    delta: "tail".to_string(),
                    partial: Arc::clone(&partial),
                },
            },
            &mut batcher,
        );
        batcher.flush(true);
        let mut text = String::new();
        let mut thinking = String::new();
        while let Ok(message) = rx.try_recv() {
            match message {
                PiMsg::TextDelta(delta) => text.push_str(&delta),
                PiMsg::ThinkingDelta(delta) => thinking.push_str(&delta),
                PiMsg::AssistantMessageStart => {}
                other => panic!("unexpected preview event: {other:?}"),
            }
        }
        // No terminal exists yet: a terminal-only repair cannot pass this.
        assert_eq!(text, "seed unindexed prefix tail");
        assert_eq!(thinking, "reason 🦀");
        assert_eq!(Arc::strong_count(&partial), 1);

        let mut finished = (*partial).clone();
        finished.content[2] = ContentBlock::Text(TextContent::new("unindexed prefix tail!"));
        let finished = ModelMessage::assistant(finished);
        for _ in 0..2 {
            dispatch_agent_event_to_ui(
                &AgentEvent::MessageEnd {
                    message: finished.clone(),
                },
                &mut batcher,
            );
        }
        batcher.flush(true);
        while let Ok(message) = rx.try_recv() {
            match message {
                PiMsg::TextDelta(delta) => text.push_str(&delta),
                PiMsg::AssistantMessageStart => {}
                other => panic!("unexpected terminal event: {other:?}"),
            }
        }
        assert_eq!(text, "seed unindexed prefix tail!");
    }

    #[test]
    fn classic_terminal_only_and_failed_responses_keep_content_once_per_message() {
        let (tx, mut rx) = mpsc::channel(32);
        let mut batcher = UiStreamDeltaBatcher::new(tx);
        for stop_reason in [StopReason::Stop, StopReason::Error, StopReason::Aborted] {
            dispatch_agent_event_to_ui(
                &AgentEvent::MessageStart {
                    message: ModelMessage::Assistant(Arc::default()),
                },
                &mut batcher,
            );
            let message = Arc::new(AssistantMessage {
                content: vec![ContentBlock::Text(TextContent::new("same response"))],
                stop_reason,
                ..Default::default()
            });
            if stop_reason != StopReason::Stop {
                dispatch_agent_event_to_ui(
                    &AgentEvent::MessageUpdate {
                        message: ModelMessage::Assistant(Arc::clone(&message)),
                        assistant_message_event: AssistantMessageEvent::Error {
                            reason: stop_reason,
                            error: Arc::clone(&message),
                        },
                    },
                    &mut batcher,
                );
            }
            dispatch_agent_event_to_ui(
                &AgentEvent::MessageEnd {
                    message: ModelMessage::Assistant(message),
                },
                &mut batcher,
            );
            batcher.flush(true);
            let mut text = String::new();
            while let Ok(message) = rx.try_recv() {
                match message {
                    PiMsg::TextDelta(delta) => text.push_str(&delta),
                    PiMsg::AssistantMessageStart => {}
                    other => panic!("unexpected terminal event: {other:?}"),
                }
            }
            assert_eq!(text, "same response");
        }
    }

    #[test]
    fn coalesces_adjacent_deltas_of_same_kind() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut batcher = UiStreamDeltaBatcher::new(tx);
        batcher.flush_interval = std::time::Duration::from_secs(60);
        batcher.last_flush = std::time::Instant::now();

        batcher.push_delta(StreamDeltaKind::Text, "Hel");
        batcher.push_delta(StreamDeltaKind::Text, "lo");
        assert!(rx.try_recv().is_err());

        batcher.flush(true);
        let msg = rx.try_recv().expect("expected coalesced text delta");
        assert!(matches!(msg, PiMsg::TextDelta(text) if text == "Hello"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn send_immediate_flushes_pending_before_tool_event() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut batcher = UiStreamDeltaBatcher::new(tx);
        batcher.flush_interval = std::time::Duration::from_secs(60);
        batcher.last_flush = std::time::Instant::now();

        batcher.push_delta(StreamDeltaKind::Text, "partial");
        batcher.send_immediate(PiMsg::ToolStart {
            name: "bash".to_string(),
            tool_id: "t1".to_string(),
        });

        let first = rx.try_recv().expect("expected flushed text delta first");
        let second = rx.try_recv().expect("expected immediate tool start second");
        assert!(matches!(first, PiMsg::TextDelta(text) if text == "partial"));
        assert!(
            matches!(second, PiMsg::ToolStart { name, tool_id } if name == "bash" && tool_id == "t1")
        );
    }

    #[test]
    fn advisor_note_dispatch_flushes_text_and_reaches_the_transcript() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut batcher = UiStreamDeltaBatcher::new(tx);
        batcher.flush_interval = std::time::Duration::from_secs(60);
        batcher.last_flush = std::time::Instant::now();
        batcher.push_delta(StreamDeltaKind::Text, "Completed review.");
        dispatch_agent_event_to_ui(
            &AgentEvent::AdvisorNote {
                level: "CONCERN".to_string(),
                rationale: "The fixture omits Unicode input.".to_string(),
            },
            &mut batcher,
        );

        let text = rx.try_recv().expect("pending answer precedes the note");
        assert!(matches!(&text, PiMsg::TextDelta(text) if text == "Completed review."));
        let mut app = build_test_app();
        let _ = app.handle_pi_message(text);
        let _ = app.handle_pi_message(rx.try_recv().expect("immediate advisor note"));
        assert!(matches!(
            app.messages.last(),
            Some(ConversationMessage { role: MessageRole::System, content, .. })
                if content == "[ADVISOR:CONCERN] The fixture omits Unicode input."
        ));
        assert!(
            rx.try_recv().is_err(),
            "one emitted note has one display event"
        );
    }

    #[test]
    fn cost_warning_preserves_live_turn_state_and_flushes_earlier_text() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut batcher = UiStreamDeltaBatcher::new(tx);
        batcher.flush_interval = std::time::Duration::from_secs(60);
        batcher.last_flush = std::time::Instant::now();
        batcher.push_delta(StreamDeltaKind::Text, "Still working.");
        dispatch_agent_event_to_ui(
            &AgentEvent::CostWarning {
                spent: 2.5,
                threshold: 2.0,
                message: "Model spend reached $2.50 (warning at $2.00).".into(),
            },
            &mut batcher,
        );
        let text = rx.try_recv().expect("text before warning");
        assert!(matches!(&text, PiMsg::TextDelta(text) if text == "Still working."));
        let mut app = build_test_app();
        app.agent_state = AgentState::Processing;
        let _ = app.handle_pi_message(text);
        let _ = app.handle_pi_message(rx.try_recv().expect("visible cost warning"));
        assert_eq!(app.agent_state, AgentState::Processing);
        assert!(matches!(
            app.messages.last(),
            Some(ConversationMessage { role: MessageRole::System, content, .. })
                if content == "Model spend reached $2.50 (warning at $2.00)."
        ));
        assert!(app.session.try_lock().unwrap().entries.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn normal_tool_updates_flush_immediately() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut batcher = UiStreamDeltaBatcher::new(tx);

        batcher.send_immediate(text_tool_update("first"));

        let msg = rx.try_recv().expect("expected immediate tool update");
        assert!(matches!(
            msg,
            PiMsg::ToolUpdate { content, .. }
                if matches!(content.first(), Some(ContentBlock::Text(text)) if text.text == "first")
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn pressure_coalesces_tool_updates_until_control_flush() {
        let (tx, mut rx) = mpsc::channel(8);
        let frame_p99 = Arc::new(AtomicU64::new(TuiPressureController::HIGH_FRAME_P99_US));
        let mut batcher = UiStreamDeltaBatcher::new_with_frame_p99(tx, frame_p99);
        batcher.last_tool_update_flush = std::time::Instant::now();

        batcher.send_immediate(text_tool_update("first"));
        batcher.send_immediate(text_tool_update("second"));
        assert!(rx.try_recv().is_err());

        batcher.send_immediate(PiMsg::ToolEnd {
            name: "bash".to_string(),
            tool_id: "t1".to_string(),
            is_error: false,
            output: None,
        });

        let first = rx.try_recv().expect("expected coalesced latest update");
        let second = rx.try_recv().expect("expected tool end after update");
        assert!(matches!(
            first,
            PiMsg::ToolUpdate { content, .. }
                if matches!(content.first(), Some(ContentBlock::Text(text)) if text.text == "second")
        ));
        assert!(matches!(second, PiMsg::ToolEnd { tool_id, .. } if tool_id == "t1"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn pressure_flushes_tool_update_when_pending_event_cap_is_hit() {
        let (tx, mut rx) = mpsc::channel(8);
        let frame_p99 = Arc::new(AtomicU64::new(TuiPressureController::HIGH_FRAME_P99_US));
        let mut batcher = UiStreamDeltaBatcher::new_with_frame_p99(tx, frame_p99);
        batcher.last_tool_update_flush = std::time::Instant::now();

        for idx in 0..TuiPressureController::HIGH_PENDING_TOOL_EVENTS {
            batcher.send_immediate(text_tool_update(&format!("chunk-{idx}")));
        }

        let msg = rx
            .try_recv()
            .expect("expected latest update after pending cap");
        assert!(matches!(
            msg,
            PiMsg::ToolUpdate { content, .. }
                if matches!(
                    content.first(),
                    Some(ContentBlock::Text(text))
                        if text.text
                            == format!(
                                "chunk-{}",
                                TuiPressureController::HIGH_PENDING_TOOL_EVENTS - 1
                            )
                )
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn pressure_flushes_tool_update_when_pending_byte_cap_is_hit() {
        let (tx, mut rx) = mpsc::channel(8);
        let frame_p99 = Arc::new(AtomicU64::new(TuiPressureController::HIGH_FRAME_P99_US));
        let mut batcher = UiStreamDeltaBatcher::new_with_frame_p99(tx, frame_p99);
        batcher.last_tool_update_flush = std::time::Instant::now();

        let chunks = ["a", "b", "c"]
            .map(|prefix| prefix.repeat(TuiPressureController::HIGH_TOOL_OUTPUT_BYTES));
        let expected_latest = "d".repeat(TuiPressureController::HIGH_TOOL_OUTPUT_BYTES);
        for chunk in &chunks {
            batcher.send_immediate(text_tool_update(chunk));
        }
        batcher.send_immediate(text_tool_update(&expected_latest));

        let msg = rx
            .try_recv()
            .expect("expected latest update after pending byte cap");
        assert!(matches!(
            msg,
            PiMsg::ToolUpdate { content, .. }
                if matches!(content.first(), Some(ContentBlock::Text(text)) if text.text == expected_latest)
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn retains_unsent_chunk_when_channel_is_full() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut batcher = UiStreamDeltaBatcher::new(tx);
        batcher.flush_interval = std::time::Duration::from_secs(60);
        batcher.last_flush = std::time::Instant::now();

        batcher.send_immediate(PiMsg::System("occupy".to_string()));
        batcher.push_delta(StreamDeltaKind::Text, "later");
        batcher.flush(true);
        assert_eq!(batcher.pending_bytes, "later".len());

        let _ = rx.try_recv().expect("expected occupied slot message");
        batcher.flush(true);

        let msg = rx.try_recv().expect("expected retained text delta");
        assert!(matches!(msg, PiMsg::TextDelta(text) if text == "later"));
        assert_eq!(batcher.pending_bytes, 0);
    }

    #[test]
    fn retains_immediate_events_when_channel_is_full() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut batcher = UiStreamDeltaBatcher::new(tx);
        batcher.flush_interval = std::time::Duration::from_secs(60);
        batcher.last_flush = std::time::Instant::now();

        // Occupy the single slot.
        batcher.send_immediate(PiMsg::System("occupy".to_string()));

        // Queue a delta and a control event while the channel is full.
        batcher.push_delta(StreamDeltaKind::Text, "before-done");
        batcher.send_immediate(PiMsg::AgentDone {
            usage: None,
            stop_reason: StopReason::Stop,
            error_message: None,
        });

        // Nothing should be dropped; queue should still hold both messages.
        assert_eq!(batcher.pending_bytes, "before-done".len());
        assert_eq!(batcher.pending.len(), 2);

        // Free slot and flush repeatedly; ordering must be preserved.
        let _ = rx.try_recv().expect("expected occupied slot message");
        batcher.flush(true);
        let first = rx.try_recv().expect("expected retained text delta");
        assert!(matches!(first, PiMsg::TextDelta(text) if text == "before-done"));

        batcher.flush(true);
        let second = rx.try_recv().expect("expected retained agent_done event");
        assert!(matches!(second, PiMsg::AgentDone { .. }));
    }

    fn classic_goal_command(
        app: &mut PiApp,
        receiver: &mut mpsc::Receiver<PiMsg>,
        args: &str,
    ) -> String {
        let _ = app.submit_message(&format!("/goal {args}"));
        assert!(
            app.goal_invocation.is_some(),
            "goal command was not admitted"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match receiver.try_recv() {
                Ok(event) => {
                    let report = match &event {
                        PiMsg::GoalFinished { message, .. } => Some(message.clone()),
                        _ => None,
                    };
                    let _ = app.handle_pi_message(event);
                    if let Some(report) = report {
                        assert!(app.agent.try_lock().is_ok(), "goal owner must be released");
                        assert!(app.goal_invocation.is_none());
                        assert_eq!(app.agent_state, AgentState::Idle);
                        return report;
                    }
                    assert_eq!(
                        app.agent_state,
                        AgentState::Processing,
                        "an intermediate goal event released foreground admission"
                    );
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(2)),
            }
        }
        panic!("classic goal did not finish: {:?}", app.status_message);
    }

    fn classic_goal_review(report: &str) -> &str {
        report
            .lines()
            .find_map(|line| line.strip_prefix("Review: "))
            .expect("goal report must retain its review receipt")
    }

    #[test]
    fn classic_goal_lifecycle_runs_natively_and_rejects_stale_receipts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("classic-goal.jsonl");
        let state = Arc::new(ContinueProbeState::default());
        let (mut app, mut receiver) = build_test_app_with_session_configuration(
            Arc::new(ContinueProbeProvider {
                state: Arc::clone(&state),
            }),
            retry_config(0, 1),
            None,
            |session| {
                let mut stored = session.session.try_lock().unwrap();
                stored.path = Some(path.clone());
                stored.session_dir = Some(directory.path().to_path_buf());
            },
        );
        let initial = classic_goal_command(&mut app, &mut receiver, "status");
        assert!(initial.contains("No goal on the current session branch"));
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        let initial_review = classic_goal_review(&initial);
        let created = classic_goal_command(
            &mut app,
            &mut receiver,
            &format!("create {initial_review} --tokens 100000 --prompts 4 -- inspect this branch"),
        );
        assert!(created.contains("Goal journal saved"), "{created}");
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        let rejected = classic_goal_command(
            &mut app,
            &mut receiver,
            &format!("run {initial_review} --steps 2"),
        );
        assert!(rejected.contains("GOAL_STALE"), "{rejected}");
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            app.agent
                .try_lock()
                .unwrap()
                .handle
                .current_goal()
                .unwrap()
                .unwrap()
                .prompts_started(),
            0
        );

        let report = classic_goal_command(
            &mut app,
            &mut receiver,
            &format!("run {} --steps 2", classic_goal_review(&created)),
        );
        assert!(report.contains("Goal run stopped: Paused"), "{report}");
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);
        let goal = app
            .agent
            .try_lock()
            .unwrap()
            .handle
            .current_goal()
            .unwrap()
            .unwrap();
        assert_eq!(goal.status(), crate::goal::GoalStatus::Paused);
        assert_eq!(goal.prompts_started(), 1);
        assert!(!goal.interrupted());
        assert!(app.pending_inputs_paused_by_time_cap);
        let reopened = runtime()
            .block_on(Session::open(path.to_str().unwrap()))
            .unwrap();
        let live = app.session.try_lock().unwrap();
        assert_eq!(reopened.header.id, live.header.id);
        assert_eq!(
            serde_json::to_value(&reopened.entries).unwrap(),
            serde_json::to_value(&live.entries).unwrap(),
            "the final report must follow durable goal and native transcript persistence"
        );
    }

    #[test]
    fn classic_goal_keeps_foreground_ownership_and_the_authored_draft() {
        let mut app = build_test_app();
        let owner = app.session.try_lock().unwrap().header.id.clone();
        app.goal_invocation = Some(GoalInvocation {
            id: "running-goal".into(),
            owner_session_id: owner.clone(),
            cancellation: GoalCancellation::default(),
        });
        app.agent_state = AgentState::Processing;
        app.extension_streaming.store(true, Ordering::SeqCst);
        app.input.set_value("Retained draft @recording.webm");
        let history_before = app.history.entries().len();
        app.queue_input(QueuedMessageKind::Steering);
        app.queue_input(QueuedMessageKind::FollowUp);
        let _ = app.submit_message("do not start another provider turn");
        let _ = app.handle_slash_command(SlashCommand::New, "");
        assert_eq!(app.input.value(), "Retained draft @recording.webm");
        assert_eq!(app.history.entries().len(), history_before);
        assert_eq!(app.message_queue.lock().unwrap().pending_count(), 0);
        assert!(app.pending_inputs.is_empty());
        app.current_response = "Settled bounded prompt output".into();
        for event in [
            PiMsg::AgentDone {
                usage: None,
                stop_reason: StopReason::Stop,
                error_message: None,
            },
            PiMsg::System("unrelated background notice".into()),
            PiMsg::AgentError("unrelated background error".into()),
            PiMsg::AgentTimeCap {
                usage: None,
                message: "bounded prompt reached its cap".into(),
            },
            PiMsg::ConversationReset {
                session_id: owner.clone(),
                messages: Vec::new(),
                usage: Usage::default(),
                status: Some("delayed reset from an earlier operation".into()),
            },
            PiMsg::GoalFinished {
                request_id: "earlier-goal".into(),
                owner_session_id: owner.clone(),
                message: "stale goal report".into(),
                pending: Vec::new(),
            },
        ] {
            let _ = app.handle_pi_message(event);
            assert_eq!(app.agent_state, AgentState::Processing);
            assert!(app.goal_invocation.is_some());
            assert!(app.extension_streaming.load(Ordering::SeqCst));
            assert_eq!(app.input.value(), "Retained draft @recording.webm");
        }
        assert!(app.messages.iter().any(|message| {
            message.role == MessageRole::Assistant
                && message.content == "Settled bounded prompt output"
        }));
        assert!(
            app.messages
                .iter()
                .all(|message| message.content != "stale goal report")
        );
        let _ = app.handle_pi_message(PiMsg::GoalFinished {
            request_id: "running-goal".into(),
            owner_session_id: owner,
            message: "Goal paused after saving its journal".into(),
            pending: Vec::new(),
        });
        assert!(app.goal_invocation.is_none());
        assert_eq!(app.agent_state, AgentState::Idle);
        assert!(!app.extension_streaming.load(Ordering::SeqCst));
        assert!(app.pending_inputs_paused_by_time_cap);
        assert_eq!(app.input.value(), "Retained draft @recording.webm");
    }

    #[test]
    fn classic_goal_refuses_admission_while_the_displayed_session_lags() {
        let mut app = build_test_app();
        let original_messages = app.messages.len();
        app.displayed_session_id = Some("previous-session".into());
        let _ = app.submit_message("/goal status");
        assert!(app.goal_invocation.is_none());
        assert_eq!(app.agent_state, AgentState::Idle);
        assert_eq!(app.messages.len(), original_messages);
        assert!(app.agent.try_lock().is_ok());
        assert!(app.session.try_lock().unwrap().entries.is_empty());
    }

    #[test]
    fn classic_goal_pause_and_ui_drop_latch_before_control_publication() {
        for drop_ui in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let state = Arc::new(ContinueProbeState::default());
            let (mut app, mut receiver) = build_test_app_with_session_configuration(
                Arc::new(ContinueProbeProvider {
                    state: Arc::clone(&state),
                }),
                retry_config(0, 1),
                None,
                |session| {
                    let mut stored = session.session.try_lock().unwrap();
                    stored.path = Some(directory.path().join("paused-goal.jsonl"));
                    stored.session_dir = Some(directory.path().to_path_buf());
                },
            );
            let initial = classic_goal_command(&mut app, &mut receiver, "status");
            let created = classic_goal_command(
                &mut app,
                &mut receiver,
                &format!(
                    "create {} -- inspect this branch",
                    classic_goal_review(&initial)
                ),
            );
            let owner = app.session.try_lock().unwrap().header.id.clone();
            let cancellation = GoalCancellation::default();
            app.goal_invocation = Some(GoalInvocation {
                id: "not-yet-published".into(),
                owner_session_id: owner,
                cancellation: cancellation.clone(),
            });
            app.agent_state = AgentState::Processing;
            let agent = Arc::clone(&app.agent);
            let mut app = Some(app);
            if drop_ui {
                drop(app.take());
            } else {
                app.as_ref().unwrap().abort_agent();
            }
            let report = runtime().block_on(Box::pin(async {
                let mut agent = OwnedMutexGuard::try_lock(agent).unwrap();
                let report = crate::goal::terminal::run_with_control(
                    &mut agent.handle,
                    &format!("step {}", classic_goal_review(&created)),
                    move |control| cancellation.publish(control),
                )
                .await
                .unwrap();
                let goal = agent.handle.current_goal().unwrap().unwrap();
                assert_eq!(goal.prompts_started(), 0);
                // Pausing before an attempt starts leaves the journal unchanged.
                assert_eq!(goal.status(), crate::goal::GoalStatus::Active);
                assert!(!goal.interrupted());
                report
            }));
            assert!(report.contains("Goal step stopped: Paused"), "{report}");
            assert_eq!(state.calls.load(Ordering::SeqCst), 0);
            assert_eq!(app.is_none(), drop_ui);
        }
    }

    #[test]
    fn review_completion_is_bound_to_its_session_and_active_request() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let owner = app.session.try_lock().expect("session").header.id.clone(); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The idle fixture session must be available to capture its owner ID.
        let original_messages = app.messages.len();
        app.agent_state = AgentState::Processing;
        app.review_request_id = Some("current-review".to_string());
        let _ = app.handle_pi_message(PiMsg::ReviewFinished {
            owner_session_id: owner.clone(),
            request_id: "replaced-review".to_string(),
            message: "stale request".to_string(),
        });
        assert_eq!(app.agent_state, AgentState::Processing); // ubs:ignore[rust.panic.assert-macros] -- A stale request completion must not settle the active review.
        assert_eq!(app.messages.len(), original_messages); // ubs:ignore[rust.panic.assert-macros] -- A stale request must not append a report card.
        assert_eq!(app.review_request_id.as_deref(), Some("current-review")); // ubs:ignore[rust.panic.assert-macros] -- Request ownership must remain with the current review.

        let _ = app.handle_pi_message(PiMsg::ReviewFinished {
            owner_session_id: "replaced-session".to_string(),
            request_id: "current-review".to_string(),
            message: "stale session".to_string(),
        });
        assert_eq!(app.agent_state, AgentState::Processing); // ubs:ignore[rust.panic.assert-macros] -- An old session's completion cannot idle its replacement.
        assert_eq!(app.messages.len(), original_messages); // ubs:ignore[rust.panic.assert-macros] -- Session ownership must prevent stale transcript publication.
        assert!(app.review_request_id.is_none()); // ubs:ignore[rust.panic.assert-macros] -- A confirmed stale owner retires that review request ID.

        app.review_request_id = Some("accepted-review".to_string());
        let _ = app.handle_pi_message(PiMsg::ReviewFinished {
            owner_session_id: owner,
            request_id: "accepted-review".to_string(),
            message: "current review report".to_string(),
        });
        assert_eq!(app.agent_state, AgentState::Idle); // ubs:ignore[rust.panic.assert-macros] -- A current owned completion must settle the review.
        assert!(app.review_request_id.is_none()); // ubs:ignore[rust.panic.assert-macros] -- Successful completion retires request ownership.
        assert!(
            matches!(app.messages.last(), Some(ConversationMessage { content, .. }) if content == "current review report")
        ); // ubs:ignore[rust.panic.assert-macros] -- Only the current review report may reach the transcript.
        eprintln!(
            "{}",
            serde_json::json!({"schema":"pi.review.test.v1","case":"classic_review_ownership","outcome":"stale completions ignored; current completion settles review"})
        );
    }

    #[test]
    fn classic_handoff_runs_the_native_transaction_and_refreshes_both_views() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("classic-handoff.jsonl");
        let state = Arc::new(ContinueProbeState::default());
        let (mut app, mut receiver) = build_test_app_with_session_configuration(
            Arc::new(ContinueProbeProvider {
                state: Arc::clone(&state),
            }),
            Config::default(),
            None,
            |session| {
                let mut stored = session.session.try_lock().unwrap();
                stored.path = Some(path.clone());
                stored.session_dir = Some(directory.path().to_path_buf());
                stored.append_message(SessionMessage::User {
                    content: UserContent::Text("Earlier authored migration decision".into()),
                    timestamp: None,
                });
                // Larger than the normal recent budget, so the native safe
                // boundary retains this entire current turn without cutting it.
                stored.append_message(SessionMessage::User {
                    content: UserContent::Text("retained native tail ".repeat(8192)),
                    timestamp: None,
                });
                session
                    .agent
                    .replace_messages(stored.to_messages_for_current_path());
            },
        );
        let owner = app.session.try_lock().unwrap().header.id.clone();
        runtime().block_on(async {
            let cx = Cx::for_request();
            app.session.lock(&cx).await.unwrap().save().await.unwrap();
        });
        let _ = app.submit_message("/handoff preserve migration decisions");
        assert!(app.handoff_request_id.is_some());
        assert_eq!(app.agent_state, AgentState::Processing);
        let events = drive_turn(&mut app, &mut receiver);
        assert!(
            matches!(events.last(), Some(PiMsg::HandoffFinished { event, .. })
            if matches!(event.as_ref(), PiMsg::ConversationReset { .. }))
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);
        assert_eq!(app.agent_state, AgentState::Idle);
        assert!(app.abort_handle.is_none());
        assert!(app.handoff_request_id.is_none());
        assert!(!app.extension_compacting.load(Ordering::SeqCst));
        assert_eq!(app.messages.len(), 2);
        assert!(
            app.status_message
                .as_deref()
                .unwrap()
                .starts_with("Handoff saved")
        );
        let reopened = runtime()
            .block_on(Session::open(path.to_str().unwrap()))
            .unwrap();
        assert_eq!(reopened.header.id, owner);
        assert_eq!(reopened.entries.len(), 3);
        assert!(reopened.entries.iter().any(|entry| matches!(entry,
            SessionEntry::Compaction(compaction) if compaction.details.as_ref().unwrap()["mode"] == "handoff")));
        // The summary and these timestamp-less rows are re-stamped on every
        // projection, so only their timestamps may differ from the reopened file.
        let (live, durable) =
            reopened.current_path_comparison_values(app.agent.try_lock().unwrap().messages());
        assert_eq!(live, durable);
        eprintln!(
            "{}",
            json!({"schema":"pi.handoff.ui.test.v1","case":"classic_native_transaction"})
        );
    }

    #[test]
    fn classic_handoff_refusal_releases_busy_and_report_stays_explicit() {
        let state = Arc::new(ContinueProbeState::default());
        let (mut app, mut receiver) =
            build_test_app_with_provider(Arc::new(ContinueProbeProvider {
                state: Arc::clone(&state),
            }));
        let _ = app.submit_message("/handoff --report");
        assert!(app.handoff_request_id.is_none());
        assert_eq!(app.agent_state, AgentState::Idle);
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        let _ = app.submit_message("/handoff --unknown target");
        assert!(
            app.status_message
                .as_deref()
                .unwrap()
                .contains("Usage: /handoff")
        );
        assert!(app.handoff_request_id.is_none());
        let _ = app.submit_message("/handoff human is a focus, not a recipient");
        assert!(app.handoff_request_id.is_some());
        let events = drive_turn(&mut app, &mut receiver);
        assert!(
            matches!(events.last(), Some(PiMsg::HandoffFinished { event, .. })
            if matches!(event.as_ref(), PiMsg::AgentError(message) if message.contains("Nothing safe to hand off")))
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        assert_eq!(app.agent_state, AgentState::Idle);
        assert!(app.abort_handle.is_none());
        assert!(app.handoff_request_id.is_none());
        assert!(!app.extension_compacting.load(Ordering::SeqCst));
        assert!(app.session.try_lock().unwrap().entries.is_empty());
    }

    #[test]
    fn classic_handoff_keeps_request_ownership_through_busy_snapshot_retries() {
        let (mut app, _receiver) = build_test_app_with_provider(Arc::new(DummyProvider));
        let store = Arc::clone(&app.session);
        let held = store.try_lock().unwrap();
        let owner = held.header.id.clone();
        let (abort, signal) = AbortHandle::new();
        app.handoff_request_id = Some("current-handoff".into());
        app.abort_handle = Some(abort);
        app.agent_state = AgentState::Processing;
        app.extension_compacting.store(true, Ordering::SeqCst);
        let terminal = PiMsg::HandoffFinished {
            request_id: "current-handoff".into(),
            event: Box::new(PiMsg::ConversationReset {
                session_id: owner,
                messages: Vec::new(),
                usage: Usage::default(),
                status: Some("Handoff saved".into()),
            }),
        };
        assert!(
            app.handle_pi_message_with_session_retry(terminal.clone(), 1)
                .is_some()
        );
        let _ = app.handle_pi_message(PiMsg::AgentError("unrelated background error".into()));
        let _ = app.handle_pi_message(PiMsg::AgentDone {
            usage: None,
            stop_reason: StopReason::Stop,
            error_message: None,
        });
        let _ = app.handle_pi_message(PiMsg::HandoffFinished {
            request_id: "older-handoff".into(),
            event: Box::new(PiMsg::System("stale".into())),
        });
        assert_eq!(app.handoff_request_id.as_deref(), Some("current-handoff"));
        assert_eq!(app.agent_state, AgentState::Processing);
        assert!(app.abort_handle.is_some());
        app.input.set_value("Keep this draft");
        app.queue_input(QueuedMessageKind::FollowUp);
        assert_eq!(app.input.value(), "Keep this draft");
        assert_eq!(app.message_queue.lock().unwrap().pending_count(), 0);
        app.abort_agent();
        assert!(signal.is_aborted());
        assert!(
            app.handle_pi_message_with_session_retry(terminal, 0)
                .is_none()
        );
        assert_eq!(app.agent_state, AgentState::Idle);
        assert!(app.handoff_request_id.is_none());
        assert!(app.abort_handle.is_none());
        assert!(!app.extension_compacting.load(Ordering::SeqCst));
        assert!(
            app.status_message
                .as_deref()
                .unwrap()
                .contains("Handoff saved")
        );
        assert!(
            app.status_message
                .as_deref()
                .unwrap()
                .contains("display refresh")
        );
        drop(held);
    }

    #[test]
    fn classic_mcp_auth_keeps_ownership_until_its_matching_completion() {
        let state = Arc::new(ContinueProbeState::default());
        let (mut app, _receiver) = build_test_app_with_provider(Arc::new(ContinueProbeProvider {
            state: Arc::clone(&state),
        }));
        let (abort, signal) = AbortHandle::new();
        app.mcp_auth_request_id = Some("current-auth".into());
        app.abort_handle = Some(abort);
        app.agent_state = AgentState::Processing;
        for notice in [
            PiMsg::SystemNote("Open the sign-in URL".into()),
            PiMsg::System("An older MCP test completed".into()),
            PiMsg::AgentError("Unrelated background task failed".into()),
            PiMsg::AgentDone {
                usage: None,
                stop_reason: StopReason::Stop,
                error_message: None,
            },
            PiMsg::McpAuthFinished {
                request_id: "older-auth".into(),
                message: "stale".into(),
            },
        ] {
            let _ = app.handle_pi_message(notice);
            assert_eq!(app.mcp_auth_request_id.as_deref(), Some("current-auth"));
            assert_eq!(app.agent_state, AgentState::Processing);
            assert!(app.abort_handle.is_some());
        }
        app.input.set_value("Keep this draft");
        app.queue_input(QueuedMessageKind::FollowUp);
        assert_eq!(app.input.value(), "Keep this draft");
        assert_eq!(app.message_queue.lock().unwrap().pending_count(), 0);
        let _ = app.submit_message("must wait for authentication");
        assert_eq!(state.calls.load(Ordering::SeqCst), 0);
        app.abort_agent();
        assert!(signal.is_aborted());
        let _ = app.handle_pi_message(PiMsg::McpAuthFinished {
            request_id: "current-auth".into(),
            message: "Authentication cancelled".into(),
        });
        assert_eq!(app.agent_state, AgentState::Idle);
        assert!(app.mcp_auth_request_id.is_none());
        assert!(app.abort_handle.is_none());
        assert!(app.session.try_lock().unwrap().entries.is_empty());
    }

    #[test]
    fn session_bound_events_reject_stale_input_and_display_notes() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();
        app.agent_state = AgentState::Processing;
        let original_messages = app.messages.len();

        let _ = app.handle_pi_message(PiMsg::EnqueuePendingInput {
            session_id: "replaced-session".to_string(),
            input: PendingInput::GeneratedText("stale input".to_string()),
        });
        let _ = app.handle_pi_message(PiMsg::SessionSystemNote {
            owner_session_id: "replaced-session".to_string(),
            message: "stale tan card".to_string(),
        });
        assert!(
            app.pending_inputs.is_empty(),
            "an in-transit input from the old session must not enter the new queue"
        );
        assert_eq!(
            app.messages.len(),
            original_messages,
            "an old session's display card must not enter the new transcript"
        );

        let _ = app.handle_pi_message(PiMsg::EnqueuePendingInput {
            session_id: session_id.clone(),
            input: PendingInput::GeneratedText("current input".to_string()),
        });
        assert!(
            app.pending_inputs.is_empty(),
            "session-bound input must also fail closed while a transition owns the UI"
        );
        app.agent_state = AgentState::Idle;
        // Deliver the current session's card while no turn is running: an
        // accepted input starts its turn on a spawned task that takes the
        // Session lock, and `session_event_ownership` would then defer the
        // card through the busy-retry path instead of appending it.
        let _ = app.handle_pi_message(PiMsg::SessionSystemNote {
            owner_session_id: session_id.clone(),
            message: "current tan card".to_string(),
        });
        assert!(matches!(
            app.messages.last(),
            Some(ConversationMessage { role: MessageRole::System, content, .. })
                if content == "current tan card"
        ));
        let _ = app.handle_pi_message(PiMsg::EnqueuePendingInput {
            session_id,
            input: PendingInput::GeneratedText("current input".to_string()),
        });
        // Submissions run the turn on a spawned task and return no `Cmd`
        // (`submit_content_with_display_and_keyword_source` ends with `None`),
        // so the observable effect of an accepted input is the state change.
        assert!(
            matches!(app.agent_state, AgentState::Processing),
            "current idle-session input must still run"
        );
    }

    #[test]
    fn async_model_completion_refreshes_current_selection_and_rejects_replaced_owner() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let session_id = app.session.try_lock().unwrap().header.id.clone();
        let (provider, model) = app.agent.try_lock().unwrap().handle.model();
        app.model = "stale/display".to_string();
        let agent = Arc::clone(&app.agent);
        let held = agent.try_lock().unwrap();
        assert!(
            app.handle_pi_message(PiMsg::SessionModelChanged {
                owner_session_id: session_id.clone(),
                message: "pending restart".to_string(),
            })
            .is_some(),
            "a contended model refresh must be retried"
        );
        drop(held);
        let _ = app.handle_pi_message(PiMsg::SessionModelChanged {
            owner_session_id: session_id.clone(),
            message: "restart completed".to_string(),
        });
        assert_eq!(app.model, format!("{provider}/{model}"));
        assert_eq!(app.status_message.as_deref(), Some("restart completed"));

        app.session.try_lock().unwrap().header.id = "replacement-session".to_string();
        app.model = "replacement/display".to_string();
        let count = app.messages.len();
        let _ = app.handle_pi_message(PiMsg::SessionModelChanged {
            owner_session_id: session_id,
            message: "obsolete restart".to_string(),
        });
        assert_eq!(app.model, "replacement/display");
        assert_eq!(app.messages.len(), count);
    }

    #[test]
    fn open_tree_event_is_bound_to_its_originating_session() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let current_session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();

        let _ = app.handle_pi_message(PiMsg::OpenTree {
            owner_session_id: "replaced-session".to_string(),
            initial_selected_id: None,
            label: Some("stale tree".to_string()),
        });
        assert!(
            app.tree_ui.is_none(),
            "an old session's async tree request must not open in its replacement"
        );

        let _ = app.handle_pi_message(PiMsg::OpenTree {
            owner_session_id: current_session_id,
            initial_selected_id: None,
            label: Some("current tree".to_string()),
        });
        assert!(
            app.tree_ui.is_some(),
            "the current idle session's tree request must still open"
        );
    }

    #[test]
    fn classic_fork_drafts_edit_native_content_without_reopening_file_names() {
        for edited in ["Revise @missing-original.wav", ""] {
            let state = Arc::new(ContinueProbeState::default());
            let (mut app, mut events) =
                build_test_app_with_provider(Arc::new(ContinueProbeProvider {
                    state: Arc::clone(&state),
                }));
            let owner = app.session.try_lock().unwrap().header.id.clone();
            let content = crate::session::fork_tests::multimodal_content();
            let _ = app.handle_pi_message(PiMsg::RestoreForkInput {
                owner_session_id: owner,
                branch_anchor: None,
                text: crate::session::fork_tests::MULTIMODAL_TEXT.to_string(),
                content: content.clone(),
            });
            assert!(app.fork_draft.is_some());
            app.input.set_value(edited);
            let _ = app.submit_message(edited);
            assert!(app.fork_draft.is_none());
            wait_for_agent_done(&mut events);
            assert_eq!(state.calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                *state.received_media.lock().unwrap(),
                vec!["d29ybGQ=", "dmlkZW8="]
            );
            let expected = crate::session::edit_fork_content(
                &content,
                crate::session::fork_tests::MULTIMODAL_TEXT,
                edited,
            );
            let session = app.session.try_lock().unwrap();
            let messages = session.to_messages_for_current_path();
            let user = messages
                .iter()
                .find_map(|message| match message {
                    ModelMessage::User(user) => Some(&user.content),
                    _ => None,
                })
                .expect("submitted user content");
            assert_eq!(
                serde_json::to_value(user).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }

    #[test]
    fn fork_input_guard_survives_an_unpolled_drop_and_a_full_event_channel() {
        let returned = Arc::new(StdMutex::new(VecDeque::new()));
        let (events, _receiver) = mpsc::channel(1);
        events
            .try_send(PiMsg::System("channel already full".into()))
            .unwrap();
        let content = crate::session::fork_tests::multimodal_content();
        let draft = ForkDraft {
            owner_session_id: "original session".into(),
            branch_anchor: Some("original branch".into()),
            text: crate::session::fork_tests::MULTIMODAL_TEXT.into(),
            content: content.clone(),
        };
        let recovery = ForkInputRecovery::new(draft, Arc::clone(&returned), events.clone());
        let unpolled = async move {
            let _recovery = recovery;
            futures::future::pending::<()>().await;
        };
        drop(unpolled);
        let returned = returned
            .lock()
            .unwrap()
            .pop_front()
            .expect("recover before first poll");
        assert_eq!(returned.draft.owner_session_id, "original session");
        assert_eq!(
            returned.draft.branch_anchor.as_deref(),
            Some("original branch")
        );
        assert_eq!(
            serde_json::to_value(&returned.draft.content).unwrap(),
            serde_json::to_value(content).unwrap()
        );

        let inbox = Arc::new(StdMutex::new(VecDeque::new()));
        let recovery = ForkInputRecovery::new(returned.draft, Arc::clone(&inbox), events);
        recovery.handed_off.store(true, Ordering::Release);
        drop(recovery);
        assert!(
            inbox.lock().unwrap().is_empty(),
            "consumed input must never be replayed"
        );
    }

    #[test]
    fn classic_fork_startup_failure_returns_exact_edited_input_behind_a_newer_draft() {
        for cancelled_before_spawn in [false, true] {
            let state = Arc::new(ContinueProbeState::default());
            let (mut app, mut events) =
                build_test_app_with_provider(Arc::new(ContinueProbeProvider {
                    state: Arc::clone(&state),
                }));
            let owner = app.session.try_lock().unwrap().header.id.clone();
            app.agent
                .try_lock()
                .unwrap()
                .handle
                .session()
                .provider_admission_gate()
                .block("fixture requires durable recovery".into());
            let content = crate::session::edit_fork_content(
                &crate::session::fork_tests::multimodal_content(),
                crate::session::fork_tests::MULTIMODAL_TEXT,
                "edited before failed startup",
            );
            // Exercise the boundary after UI preflight: startup may fail or
            // its initiating region may be cancelled before the task runs.
            let recovery = ForkInputRecovery::new(
                ForkDraft {
                    owner_session_id: owner.clone(),
                    branch_anchor: None,
                    text: "edited before failed startup".into(),
                    content: content.clone(),
                },
                Arc::clone(&app.returned_fork_inputs),
                app.event_tx.clone(),
            );
            app.active_fork_submission = Some(recovery.request_id);
            let current = cancelled_before_spawn.then(|| {
                let cx = Cx::for_testing();
                cx.set_cancel_requested(true);
                Cx::set_current(Some(cx))
            });
            app.spawn_recoverable_turn(
                Some(UserContent::Blocks(content.clone())),
                Some("edited before failed startup".into()),
                Some(recovery),
            );
            drop(current);
            app.input.set_value("newer draft");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while app.parked_fork_drafts.is_empty() && std::time::Instant::now() < deadline {
                if let Ok(event) = events.try_recv() {
                    let _ = app.handle_pi_message(event);
                }
                app.apply_parked_fork_draft();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(state.calls.load(Ordering::SeqCst), 0);
            assert_eq!(app.input.value(), "newer draft");
            assert_eq!(app.parked_fork_drafts.len(), 1);
            app.input.reset();
            app.apply_parked_fork_draft();
            let draft = app.fork_draft.as_ref().unwrap();
            assert_eq!(draft.owner_session_id, owner);
            assert_eq!(draft.text, "edited before failed startup");
            assert_eq!(
                serde_json::to_value(&draft.content).unwrap(),
                serde_json::to_value(content).unwrap(),
            );
        }
    }

    #[test]
    fn classic_fork_drafts_survive_newer_private_and_failed_editor_owners() {
        let (mut app, _events) = build_test_app_with_provider(Arc::new(DummyProvider));
        let owner = app.session.try_lock().unwrap().header.id.clone();
        app.input.set_value("newer draft");
        let content = crate::session::fork_tests::multimodal_content();
        for session_id in ["stale session".to_string(), owner.clone()] {
            let _ = app.handle_pi_message(PiMsg::RestoreForkInput {
                owner_session_id: session_id,
                branch_anchor: None,
                text: crate::session::fork_tests::MULTIMODAL_TEXT.to_string(),
                content: content.clone(),
            });
            assert_eq!(app.input.value(), "newer draft");
        }
        assert_eq!(app.parked_fork_drafts.len(), 2);
        app.input.reset();
        app.apply_parked_fork_draft();
        app.input.set_value("edited fork text");
        app.session.try_lock().unwrap().header.id = "replacement".to_string();
        let _ = app.submit_message("edited fork text");
        assert!(app.fork_draft.is_some());
        assert_eq!(app.input.value(), "edited fork text");
        app.session.try_lock().unwrap().header.id = owner;
        assert!(
            app.begin_login_attempt(Path::new("fork-fixture-auth.json"))
                .is_some()
        );
        assert!(app.fork_draft.is_none());
        app.input.set_value("private credential");
        app.apply_parked_fork_draft();
        assert_eq!(app.input.value(), "private credential");
        assert!(app.retire_login());
        app.apply_parked_fork_draft();
        assert_eq!(app.input.value(), "edited fork text");
        let draft = app.fork_draft.as_ref().unwrap();
        assert_eq!(draft.content.len(), 4);
        assert!(
            !serde_json::to_string(&draft.content)
                .unwrap()
                .contains("private credential")
        );
    }

    #[test]
    fn set_editor_text_event_is_bound_to_its_originating_session() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let current_session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();
        app.input.set_value("current draft");

        let _ = app.handle_pi_message(PiMsg::SetEditorText {
            owner_session_id: "replaced-session".to_string(),
            text: "stale branch prompt".to_string(),
        });
        assert_eq!(
            app.input.value(),
            "current draft",
            "an old session's branch prompt must not overwrite the replacement editor"
        );

        let _ = app.handle_pi_message(PiMsg::SetEditorText {
            owner_session_id: current_session_id,
            text: "current branch prompt".to_string(),
        });
        assert_eq!(app.input.value(), "current branch prompt");
    }

    #[test]
    fn continue_pending_input_runs_agent_without_new_user_message() {
        let state = Arc::new(ContinueProbeState::default());
        let provider: Arc<dyn Provider> = Arc::new(ContinueProbeProvider {
            state: Arc::clone(&state),
        });
        let (mut app, mut event_rx) = build_test_app_with_provider(provider);

        runtime().block_on(async {
            let cx = Cx::for_request();
            let mut guard = asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &cx)
                .await
                .expect("lock session");
            guard.append_model_message(ModelMessage::Custom(CustomMessage {
                content: "continue-now".to_string(),
                custom_type: "note".to_string(),
                display: true,
                details: None,
                timestamp: 0,
            }));
        });

        let session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();
        let _ = app.handle_pi_message(PiMsg::EnqueuePendingInput {
            session_id,
            input: PendingInput::Continue,
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut saw_done = false;
        while std::time::Instant::now() < deadline {
            match event_rx.try_recv() {
                Ok(PiMsg::AgentDone { error_message, .. }) => {
                    saw_done = true;
                    if let Some(err) = error_message {
                        println!("AgentDone error: {}", err);
                    }
                }
                Ok(PiMsg::AgentError(err)) => {
                    println!("AgentError: {}", err);
                }
                Ok(_) => {}
                Err(_) => {}
            }

            if saw_done && state.calls.load(Ordering::SeqCst) == 1 {
                break;
            }

            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        if state.calls.load(Ordering::SeqCst) == 0 {
            println!("Status message: {:?}", app.status_message);
        }

        assert!(saw_done, "submit_message path should finish an agent turn");
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);
        assert!(
            state.saw_custom_message.load(Ordering::SeqCst),
            "continue path should reuse the injected custom message as provider context"
        );
        assert!(
            !state.saw_user_message.load(Ordering::SeqCst),
            "continue path should not synthesize a user message"
        );
    }

    #[test]
    fn ordinary_prompt_applies_before_agent_start_messages_and_system_prompt_once() {
        let state = Arc::new(BeforeAgentStartProbeState::default());
        let provider: Arc<dyn Provider> = Arc::new(BeforeAgentStartProbeProvider {
            state: Arc::clone(&state),
            expected_system_prompt: "hook-system",
        });
        let (mut app, mut event_rx) = build_test_app_with_provider(provider);
        runtime().block_on(async {
            let cx = Cx::for_request();
            let mut guard = asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.agent), &cx)
                .await
                .expect("lock agent");
            guard.set_system_prompt(Some("base-system".to_string()));
        });
        app.extensions = Some(build_test_extension_manager_with_before_agent_start_output(
            &json!({
                "systemPrompt": "hook-system",
                "messages": [{
                    "customType": "hook-note",
                    "content": "injected",
                    "display": false
                }]
            }),
        ));
        app.agent
            .try_lock()
            .expect("lock agent")
            .handle
            .session_mut()
            .extensions = app
            .extensions
            .clone()
            .map(crate::extensions::ExtensionRegion::new);

        let _ = app.submit_message("hello");
        wait_for_agent_done(&mut event_rx);

        assert_eq!(state.calls.load(Ordering::SeqCst), 1);
        assert!(state.saw_user_message.load(Ordering::SeqCst));
        assert!(state.saw_custom_message.load(Ordering::SeqCst));
        assert!(state.saw_user_before_custom.load(Ordering::SeqCst));
        assert!(state.saw_expected_system_prompt.load(Ordering::SeqCst));
        runtime().block_on(async {
            let cx = Cx::for_request();
            let guard = asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.agent), &cx)
                .await
                .expect("lock agent");
            assert_eq!(guard.system_prompt(), Some("base-system"));
        });
    }

    #[test]
    fn ordinary_prompt_keeps_base_context_when_before_agent_start_has_no_mutation() {
        let state = Arc::new(BeforeAgentStartProbeState::default());
        let provider: Arc<dyn Provider> = Arc::new(BeforeAgentStartProbeProvider {
            state: Arc::clone(&state),
            expected_system_prompt: "base-system",
        });
        let (mut app, mut event_rx) = build_test_app_with_provider(provider);
        runtime().block_on(async {
            let cx = Cx::for_request();
            let mut guard = asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.agent), &cx)
                .await
                .expect("lock agent");
            guard.set_system_prompt(Some("base-system".to_string()));
        });
        app.extensions = Some(build_test_extension_manager_with_before_agent_start_output(
            &json!({}),
        ));
        app.agent
            .try_lock()
            .expect("lock agent")
            .handle
            .session_mut()
            .extensions = app
            .extensions
            .clone()
            .map(crate::extensions::ExtensionRegion::new);

        let _ = app.submit_message("hello");
        wait_for_agent_done(&mut event_rx);

        assert_eq!(state.calls.load(Ordering::SeqCst), 1);
        assert!(state.saw_user_message.load(Ordering::SeqCst));
        assert!(!state.saw_custom_message.load(Ordering::SeqCst));
        assert!(!state.saw_user_before_custom.load(Ordering::SeqCst));
        assert!(state.saw_expected_system_prompt.load(Ordering::SeqCst));
    }

    #[test]
    fn registered_classic_command_owns_its_token_and_arguments() {
        let raw_args = r#"--message "hello world"   --force"#;
        let (mut app, mut event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let directory = tempfile::tempdir().expect("extension directory");
        let entry = directory.path().join("classic-command.mjs");
        std::fs::write(
            &entry,
            r"export default function(pi) {
                pi.registerCommand('HeLp', { handler: args => args });
            }",
        )
        .expect("write command fixture");
        app.extensions = Some(runtime().block_on(async {
            let mut agent = app.agent.try_lock().expect("idle agent");
            agent
                .handle
                .session_mut()
                .enable_extensions(&[], directory.path(), None, &[entry])
                .await
                .expect("load command");
            agent.handle.extension_manager().expect("manager").clone()
        }));
        assert!(app.registered_extension_command("/helper").is_none());
        assert!(app.registered_extension_command("help").is_none());
        let input = format!("/help   {raw_args}");
        app.input.set_value(&input);
        app.queue_input(QueuedMessageKind::Steering);
        assert_eq!(app.input.value(), input);
        assert!(
            app.status_message.as_deref().is_some_and(
                |status| status.contains("/HeLp") && status.contains("cannot be queued")
            )
        );
        let _ = app.submit_message(&input);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut completion = None;
        let mut agent_error = None;
        while std::time::Instant::now() < deadline {
            match event_rx.try_recv() {
                Ok(PiMsg::ExtensionCommandDone {
                    display, is_error, ..
                }) => {
                    assert!(!is_error, "unexpected extension command error: {display}");
                    completion = Some(display);
                    break;
                }
                Ok(PiMsg::AgentError(err)) => {
                    agent_error = Some(err);
                    break;
                }
                Ok(_) | Err(_) => {}
            }

            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert!(
            agent_error.is_none(),
            "unexpected agent error while running extension command: {}",
            agent_error.unwrap_or_default()
        );
        assert_eq!(
            completion.as_deref(),
            Some(raw_args),
            "timed out waiting for extension command completion"
        );
    }

    /// A save in a cancelled region is refused outright, not spawned to die.
    ///
    /// This used to assert the spawned task reached the session lock and
    /// reported "Failed to lock session". Unreachable under a cancel-correct
    /// runtime, for the same reason as the turn case below: the task is
    /// cancelled at its first await, so no message it tries to send arrives.
    /// `spawn_save_session` now declines before spawning and logs it, which is
    /// the only place left that can still be heard (bd-k01i6).
    ///
    /// What this pins is that the call returns promptly and takes nothing: the
    /// held guard proves no task queued behind the session lock.
    #[test]
    fn spawn_save_session_in_a_cancelled_region_is_refused_without_spawning() {
        let (app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));

        runtime().block_on(async {
            let hold_cx = Cx::for_request();
            let held_guard =
                asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &hold_cx)
                    .await
                    .expect("lock session");

            let ambient_cx = Cx::for_testing();
            ambient_cx.set_cancel_requested(true);
            let _current = Cx::set_current(Some(ambient_cx));

            app.spawn_save_session();

            // Dropping the guard hands the lock to whatever is queued for it.
            // Nothing should be: the save was declined before it spawned.
            drop(held_guard);

            let probe_cx = Cx::for_request();
            let regained = asupersync::time::timeout(
                asupersync::time::wall_now(),
                std::time::Duration::from_secs(5),
                asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &probe_cx),
            )
            .await
            .expect("session lock must be free: nothing should have queued for it");
            assert!(
                regained.is_ok(),
                "session lock must be immediately reacquirable after a refused save"
            );
        });
    }

    /// A turn must never enter `Processing` in an already-cancelled region.
    ///
    /// This used to assert that the spawned task reached the agent lock and
    /// reported "Failed to lock agent". That contract is unreachable under a
    /// cancel-correct runtime: the task is cancelled at its FIRST await, so
    /// neither the lock failure nor any enqueue ahead of it ever runs. Measured
    /// directly — a synchronous probe at the top of the task fires, the next
    /// `enqueue_pi_event(..).await` never delivers.
    ///
    /// So the thing worth pinning is not which message arrives, it is that the
    /// UI is not left mid-turn with no way out. `submit_continue` now checks
    /// before it sets `Processing` (bd-k01i6).
    #[test]
    fn submit_continue_in_a_cancelled_region_does_not_enter_processing() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));

        runtime().block_on(async {
            let ambient_cx = Cx::for_testing();
            ambient_cx.set_cancel_requested(true);
            let _current = Cx::set_current(Some(ambient_cx));

            let cmd = app.submit_continue();

            assert!(cmd.is_none(), "a refused turn must not hand back work");
            assert!(
                matches!(app.agent_state, AgentState::Idle),
                "a turn that cannot run must leave the UI idle, not Processing: {:?}",
                app.agent_state
            );
            assert!(
                app.abort_handle.is_none(),
                "a refused turn must not leave an abort handle behind"
            );
            let status = app
                .status_message
                .as_deref()
                .expect("a refused turn must tell the user why");
            assert!(
                status.contains("already cancelled"),
                "status should name the cause: {status}"
            );
        });
    }

    /// The positive counterpart: a live region still starts a turn. Without
    /// this, the guard above could be satisfied by never starting anything.
    #[test]
    fn submit_continue_in_a_live_region_enters_processing() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));

        runtime().block_on(async {
            let ambient_cx = Cx::for_testing();
            let _current = Cx::set_current(Some(ambient_cx));

            let _ = app.submit_continue();

            assert!(
                matches!(app.agent_state, AgentState::Processing),
                "a live region must start the turn: {:?}",
                app.agent_state
            );
            assert!(
                app.status_message.is_none(),
                "a started turn should not report a refusal: {:?}",
                app.status_message
            );
        });
    }

    #[test]
    fn submit_continue_inherits_deadline_into_spawned_task() {
        struct ProbeReset;
        impl Drop for ProbeReset {
            fn drop(&mut self) {
                let mut probe = submit_continue_deadline_probe()
                    .lock()
                    .expect("lock submit_continue deadline probe");
                *probe = None;
            }
        }

        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));

        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        {
            let mut probe = submit_continue_deadline_probe()
                .lock()
                .expect("lock submit_continue deadline probe");
            assert!(
                probe.is_none(),
                "submit_continue deadline probe already installed"
            );
            *probe = Some(probe_tx);
        }
        let _probe_reset = ProbeReset;

        runtime().block_on(async {
            let cx = Cx::for_request();
            let mut guard = asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &cx)
                .await
                .expect("lock session");
            guard.append_model_message(ModelMessage::Custom(CustomMessage {
                content: "continue-now".to_string(),
                custom_type: "note".to_string(),
                display: true,
                details: None,
                timestamp: 0,
            }));
        });

        let expected_deadline = asupersync::time::wall_now() + std::time::Duration::from_secs(30);
        let ambient_cx = Cx::for_testing_with_budget(
            asupersync::Budget::INFINITE.with_deadline(expected_deadline),
        );
        let _current = Cx::set_current(Some(ambient_cx));

        let session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();
        let _ = app.handle_pi_message(PiMsg::EnqueuePendingInput {
            session_id,
            input: PendingInput::Continue,
        });

        let recorded = loop {
            let res = probe_rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("submit_continue deadline probe");
            if res == Some(expected_deadline) {
                break res;
            }
        };
        assert_eq!(recorded, Some(expected_deadline));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn conversation_reset_clears_session_scoped_ui_state() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        app.title_requested = true;
        app.todo_summary = Some("1 todo pending".to_string());
        app.extension_custom_active = true;
        app.extension_custom_key_queue
            .push_back("old-key".to_string());
        app.extension_custom_overlay = Some(ExtensionCustomOverlay::default());
        app.role_model_overrides.insert(
            crate::models::ModelRole::Smol,
            ("fixture-provider".to_string(), "fixture-model".to_string()),
        );
        let attempt_id = app
            .begin_login_attempt(&app.cwd.join("unused-auth.json"))
            .expect("login attempt");
        let login_signal = app
            .login_attempt
            .as_ref()
            .expect("login owner")
            .control
            .signal();
        let _ = app.handle_pi_message(PiMsg::OAuthDeviceFlowStarted {
            attempt_id,
            provider: "fixture-provider".to_string(),
            device_code: "device-code".to_string(),
            user_code: "user-code".to_string(),
            verification_uri: "https://example.test/device".to_string(),
            expires_in: 300,
        });
        assert!(app.pending_oauth.is_some());
        let current_session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();
        let _ = app.handle_pi_message(PiMsg::OpenTree {
            owner_session_id: current_session_id,
            initial_selected_id: None,
            label: Some("old session tree".to_string()),
        });
        assert!(app.tree_ui.is_some());

        let ask_tool = crate::ask::AskTool::new(crate::ask::AskPolicy::Recommended);
        let (ask_tx, mut ask_rx) = asupersync::channel::mpsc::channel(1);
        ask_tool.install_channel_ui(ask_tx);
        let mut ask_execution = Box::pin(ask_tool.execute(
            "old-session-ask-call",
            serde_json::json!({
                // validate_request requires MIN_OPTIONS (2) choices per question.
                "questions": [{"question": "Old prompt?", "options": [{"label": "Yes"}, {"label": "No"}]}]
            }),
            None,
        ));
        let ask_request = runtime().block_on(async {
            assert!(futures::poll!(ask_execution.as_mut()).is_pending());
            let cx = Cx::for_request();
            ask_rx.recv(&cx).await.expect("ask request reaches UI")
        });
        app.ask_tool = Some(ask_tool.clone());
        app.input.set_value("old session draft");
        let _ = app.handle_pi_message(PiMsg::AskUiRequest(ask_request));
        assert!(
            app.active_ask_ui.is_some(),
            "fixture must activate a real Ask waiter"
        );
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(ExtensionUiRequest::new(
            "old-session-extension",
            "confirm",
            serde_json::json!({"title": "Old extension prompt"}),
        )));
        app.input.set_value("partial old-session answer");

        let replacement_session_id = "replacement-session".to_string();
        app.session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone_from(&replacement_session_id);

        let _ = app.handle_pi_message(PiMsg::ConversationReset {
            session_id: replacement_session_id,
            messages: Vec::new(),
            usage: Usage::default(),
            status: Some("Session replaced".to_string()),
        });

        assert!(
            !app.title_requested,
            "the replacement session must be eligible for auto-title"
        );
        assert!(
            app.todo_summary.is_none(),
            "the previous session's todo footer must not leak"
        );
        assert!(
            app.pending_oauth.is_none(),
            "the previous session's OAuth continuation must not leak"
        );
        assert!(app.login_attempt.is_none());
        assert!(login_signal.is_aborted());
        assert!(
            app.role_model_overrides.is_empty(),
            "the previous session's role model overrides must not leak"
        );
        assert!(
            app.tree_ui.is_none(),
            "the previous session's tree must close"
        );
        assert!(!app.extension_custom_active);
        assert!(app.extension_custom_key_queue.is_empty());
        assert!(app.extension_custom_overlay.is_none());
        assert!(app.active_ask_ui.is_none());
        assert!(app.ask_ui_queue.is_empty());
        assert!(app.active_extension_ui.is_none());
        assert!(app.extension_ui_queue.is_empty());
        assert!(app.input_card_order.is_empty());
        assert!(app.card_draft_snapshot.is_none());
        assert!(
            app.input.value().is_empty(),
            "neither the old draft nor a partial old-card answer may enter the replacement"
        );
        let ask_error = runtime()
            .block_on(ask_execution)
            .expect_err("replacement reset must dismiss the old Ask waiter");
        assert!(ask_error.to_string().contains("dismissed"), "{ask_error}");
    }

    #[test]
    fn confirmed_replacement_retires_resume_even_when_session_refresh_is_contended() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let dir = tempfile::tempdir().expect("resume fixture");
        app.cwd = dir.path().to_path_buf();
        let old_id = {
            let mut session = app.session.try_lock().expect("session");
            session.session_dir = Some(dir.path().to_path_buf());
            runtime().block_on(session.save()).expect("accepted save");
            session.header.id.clone()
        };
        app.refresh_program_resume();
        assert_eq!(app.program_resume.target_session(), Some(old_id.as_str()));

        // Rejected ownership and deferred ownership must keep the current
        // command; only the confirmed identity commit retires it.
        let _ = app.handle_pi_message(PiMsg::ConversationReset {
            session_id: String::from("stale-session"),
            messages: Vec::new(),
            usage: Usage::default(),
            status: None,
        });
        assert_eq!(app.program_resume.target_session(), Some(old_id.as_str()));
        let store = Arc::clone(&app.session);
        let mut guard = store.try_lock().expect("hold session lock");
        let retry = app.handle_pi_message(PiMsg::ConversationReset {
            session_id: old_id.clone(),
            messages: Vec::new(),
            usage: Usage::default(),
            status: None,
        });
        assert!(retry.is_some(), "busy ownership must defer the event");
        assert_eq!(app.program_resume.target_session(), Some(old_id.as_str()));

        app.apply_confirmed_conversation_reset(
            old_id.clone(),
            Vec::new(),
            Usage::default(),
            None,
        );
        assert_eq!(
            app.program_resume.target_session(),
            Some(old_id.as_str()),
            "a same-session compaction is not a replacement"
        );

        *guard = Session::in_memory();
        let replacement_id = guard.header.id.clone();
        drop(guard);
        assert!(matches!(
            app.session_event_ownership(&replacement_id),
            SessionEventOwnership::Current
        ));
        // Reproduce another owner taking the lock after the successful
        // ownership check but before the UI commits the replacement.
        let guard = store.try_lock().expect("reacquire before UI commit");
        app.apply_confirmed_conversation_reset(
            replacement_id.clone(),
            Vec::new(),
            Usage::default(),
            None,
        );
        assert_eq!(
            app.displayed_session_id.as_deref(),
            Some(replacement_id.as_str())
        );
        assert!(
            app.program_resume.target_session().is_none(),
            "identity commit must retire the departed command immediately"
        );
        app.refresh_program_resume();
        assert!(app.program_resume.target_session().is_none());
        drop(guard);
    }

    #[test]
    fn conversation_reset_rejects_stale_session_payloads() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let old_session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();
        let replacement_session_id = "replacement-session".to_string();
        app.session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone_from(&replacement_session_id);
        app.agent_state = AgentState::Processing;
        app.messages.push(ConversationMessage {
            role: MessageRole::System,
            content: "replacement UI state".to_string(),
            thinking: None,
            collapsed: false,
        });

        let _ = app.handle_pi_message(PiMsg::ConversationReset {
            session_id: old_session_id.clone(),
            messages: Vec::new(),
            usage: Usage::default(),
            status: Some("stale reset".to_string()),
        });
        assert_eq!(app.agent_state, AgentState::Processing);
        assert_eq!(app.messages.len(), 1);
        assert_eq!(
            app.displayed_session_id.as_deref(),
            Some(old_session_id.as_str())
        );

        let _ = app.handle_pi_message(PiMsg::ConversationReset {
            session_id: replacement_session_id.clone(),
            messages: Vec::new(),
            usage: Usage::default(),
            status: Some("current reset".to_string()),
        });
        assert_eq!(app.agent_state, AgentState::Idle);
        assert!(app.messages.is_empty());
        assert_eq!(
            app.displayed_session_id.as_deref(),
            Some(replacement_session_id.as_str())
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn contended_current_session_reset_is_retried_then_applied() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();
        app.agent_state = AgentState::Processing;
        app.messages.push(ConversationMessage {
            role: MessageRole::System,
            content: "pre-reset state".to_string(),
            thinking: None,
            collapsed: false,
        });

        let session = Arc::clone(&app.session);
        let session_guard = session.try_lock().expect("hold session lock");
        let retry = app
            .handle_pi_message(PiMsg::ConversationReset {
                session_id: session_id.clone(),
                messages: Vec::new(),
                usage: Usage::default(),
                status: Some("Conversation compacted".to_string()),
            })
            .expect("a current-session event must be retried when only the lock is busy");
        let retry_message = retry
            .execute()
            .expect("session retry command must emit a message")
            .downcast::<PiMsg>()
            .expect("session retry command must emit PiMsg");
        assert!(
            matches!(
                &retry_message,
                PiMsg::SessionEventRetry {
                    attempts_remaining,
                    ..
                } if *attempts_remaining == SESSION_EVENT_LOCK_RETRY_ATTEMPTS - 1
            ),
            "a current-session event must be retried when only the lock is busy"
        );
        assert_eq!(app.agent_state, AgentState::Processing);
        assert_eq!(app.messages.len(), 1);
        drop(session_guard);

        let completed = app.handle_pi_message(retry_message);
        assert!(completed.is_none());
        assert_eq!(app.agent_state, AgentState::Idle);
        assert!(app.messages.is_empty());
        assert_eq!(
            app.status_message.as_deref(),
            Some("Conversation compacted")
        );

        let stale_session_id = format!("stale-{session_id}");
        app.agent_state = AgentState::Processing;
        app.messages.push(ConversationMessage {
            role: MessageRole::Assistant,
            content: "session B persisted transcript".to_string(),
            thinking: None,
            collapsed: false,
        });
        app.current_response.push_str("session B partial response");
        app.current_thinking.push_str("session B partial thinking");
        app.current_tool = Some("session-b-tool".to_string());
        app.current_tool_id = Some("session-b-tool-id".to_string());
        app.current_tool_summary.insert(
            "session-b-tool-id".to_string(),
            "session B invocation".to_string(),
        );
        let (abort_handle, _abort_signal) = AbortHandle::new();
        app.abort_handle = Some(abort_handle);
        app.total_usage.input = 41;
        app.todo_summary = Some("session B todo".to_string());
        app.title_requested = true;
        app.extension_ui_queue.push_back(ExtensionUiRequest::new(
            "session-b-card",
            "confirm",
            serde_json::json!({"title": "session B prompt"}),
        ));
        app.extension_streaming.store(true, Ordering::SeqCst);
        app.extension_compacting.store(true, Ordering::SeqCst);
        let session = Arc::clone(&app.session);
        let session_guard = session.try_lock().expect("hold session lock");
        let exhausted = app.handle_pi_message(PiMsg::SessionEventRetry {
            event: Box::new(PiMsg::ConversationReset {
                session_id: stale_session_id,
                messages: Vec::new(),
                usage: Usage::default(),
                status: Some("stale session A reset".to_string()),
            }),
            attempts_remaining: 0,
        });
        assert!(exhausted.is_none());
        assert_eq!(app.agent_state, AgentState::Processing);
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].content, "session B persisted transcript");
        assert_eq!(
            app.displayed_session_id.as_deref(),
            Some(session_id.as_str())
        );
        assert_eq!(app.current_response, "session B partial response");
        assert_eq!(app.current_thinking, "session B partial thinking");
        assert_eq!(app.current_tool.as_deref(), Some("session-b-tool"));
        assert_eq!(app.current_tool_id.as_deref(), Some("session-b-tool-id"));
        assert_eq!(
            app.current_tool_summary
                .get("session-b-tool-id")
                .map(String::as_str),
            Some("session B invocation")
        );
        assert!(app.abort_handle.is_some());
        assert_eq!(app.total_usage.input, 41);
        assert_eq!(app.todo_summary.as_deref(), Some("session B todo"));
        assert!(app.title_requested);
        assert_eq!(app.extension_ui_queue.len(), 1);
        assert!(app.extension_streaming.load(Ordering::SeqCst));
        assert!(app.extension_compacting.load(Ordering::SeqCst));
        assert_eq!(
            app.status_message.as_deref(),
            Some("Session remained busy; a delayed session update was not applied")
        );
        drop(session_guard);
    }

    #[test]
    fn same_session_conversation_reset_preserves_session_scoped_ui_state() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        app.title_requested = true;
        app.todo_summary = Some("1 todo pending".to_string());
        app.role_model_overrides.insert(
            crate::models::ModelRole::Smol,
            ("fixture-provider".to_string(), "fixture-model".to_string()),
        );
        let attempt_id = app
            .begin_login_attempt(&app.cwd.join("unused-auth.json"))
            .expect("login attempt");
        let _ = app.handle_pi_message(PiMsg::OAuthDeviceFlowStarted {
            attempt_id,
            provider: "fixture-provider".to_string(),
            device_code: "device-code".to_string(),
            user_code: "user-code".to_string(),
            verification_uri: "https://example.test/device".to_string(),
            expires_in: 300,
        });
        let session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();

        let _ = app.handle_pi_message(PiMsg::ConversationReset {
            session_id,
            messages: Vec::new(),
            usage: Usage::default(),
            status: Some("Conversation compacted".to_string()),
        });

        assert!(app.title_requested);
        assert_eq!(app.todo_summary.as_deref(), Some("1 todo pending"));
        assert!(app.pending_oauth.is_some());
        assert_eq!(app.role_model_overrides.len(), 1);
    }

    #[test]
    fn session_title_suggestion_is_bound_to_its_originating_session() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let current_session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();

        let _ = app.handle_pi_message(PiMsg::SessionTitleSuggestion {
            owner_session_id: "replaced-session".to_string(),
            title: "stale title".to_string(),
        });
        assert!(
            app.session
                .try_lock()
                .expect("lock session")
                .get_name()
                .is_none(),
            "a title generated for an old session must not rename its replacement"
        );

        let _ = app.handle_pi_message(PiMsg::SessionTitleSuggestion {
            owner_session_id: current_session_id.clone(),
            title: "current title".to_string(),
        });
        assert!(
            app.session
                .try_lock()
                .expect("lock session")
                .get_name()
                .is_none(),
            "a notification must not install an unpersisted title"
        );
        app.session
            .try_lock()
            .expect("lock session")
            .set_name("current title");
        let _ = app.handle_pi_message(PiMsg::SessionTitleSuggestion {
            owner_session_id: current_session_id,
            title: "current title".to_string(),
        });
        assert_eq!(
            app.session
                .try_lock()
                .expect("lock session")
                .get_name()
                .as_deref(),
            Some("current title")
        );
        assert_eq!(
            app.status_message.as_deref(),
            Some("Session named: current title")
        );
    }

    #[test]
    fn conversation_reset_syncs_runtime_model_and_thinking_from_session_header() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let mut next = model_entry("openai", "gpt-4o");
        next.model.reasoning = false;
        app.available_models.push(next.clone());
        // Session-header sync resolves against the session registry that PiApp
        // seeds at construction, not the later-extended picker list.
        app.agent
            .try_lock()
            .expect("lock agent")
            .handle
            .session_mut()
            .set_model_registry(crate::models::ModelRegistry::from_entries_for_tests(
                app.available_models.clone(),
            ));

        let session_id = runtime().block_on(async {
            let cx = Cx::for_request();
            let mut session_guard =
                asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &cx)
                    .await
                    .expect("lock session");
            session_guard.header.provider = Some(next.model.provider.clone());
            session_guard.header.model_id = Some(next.model.id.clone());
            session_guard.header.thinking_level = Some("high".to_string());
            session_guard.header.id.clone()
        });

        let _ = app.handle_pi_message(PiMsg::ConversationReset {
            session_id,
            messages: Vec::new(),
            usage: Usage::default(),
            status: Some("Session resumed".to_string()),
        });

        assert_eq!(app.model, "openai/gpt-4o");
        assert_eq!(app.model_entry.model.provider, "openai");
        assert_eq!(app.model_entry.model.id, "gpt-4o");
        assert_eq!(app.status_message.as_deref(), Some("Session resumed"));

        let shared = app
            .model_entry_shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(shared.model.provider, "openai");
        assert_eq!(shared.model.id, "gpt-4o");
        drop(shared);

        let agent_guard = runtime().block_on(async {
            asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.agent), &Cx::for_request())
                .await
                .expect("lock agent")
        });
        assert_eq!(agent_guard.provider().name(), "openai");
        assert_eq!(agent_guard.provider().model_id(), "gpt-4o");
        assert_eq!(
            agent_guard.stream_options().thinking_level,
            Some(crate::model::ThinkingLevel::Off)
        );
    }

    #[test]
    fn fast_tree_navigation_syncs_runtime_model_and_thinking_from_target_branch() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let mut next = model_entry("openai", "gpt-4o");
        next.model.reasoning = false;
        app.available_models.push(next.clone());
        // Branch sync resolves against the session registry that PiApp seeds
        // at construction, not the later-extended picker list.
        app.agent
            .try_lock()
            .expect("lock agent")
            .handle
            .session_mut()
            .set_model_registry(crate::models::ModelRegistry::from_entries_for_tests(
                app.available_models.clone(),
            ));

        let (session_id, current_leaf_id, target_leaf_id) = runtime().block_on(async {
            let cx = Cx::for_request();
            let mut session_guard =
                asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &cx)
                    .await
                    .expect("lock session");
            let root_id = session_guard.append_message(crate::session::SessionMessage::User {
                content: crate::model::UserContent::Text("root".to_string()),
                timestamp: Some(0),
            });
            let current_leaf_id =
                session_guard.append_message(crate::session::SessionMessage::User {
                    content: crate::model::UserContent::Text("current".to_string()),
                    timestamp: Some(0),
                });
            assert!(session_guard.create_branch_from(&root_id));
            session_guard.append_model_change(next.model.provider.clone(), next.model.id.clone());
            session_guard.append_thinking_level_change("high".to_string());
            let target_leaf_id =
                session_guard.append_message(crate::session::SessionMessage::User {
                    content: crate::model::UserContent::Text("target".to_string()),
                    timestamp: Some(0),
                });
            assert!(session_guard.navigate_to(&current_leaf_id));
            (
                session_guard.header.id.clone(),
                Some(current_leaf_id),
                Some(target_leaf_id),
            )
        });

        app.save_enabled = false;
        let switched = app.start_tree_navigation(
            super::super::tree::PendingTreeNavigation {
                session_id,
                old_leaf_id: current_leaf_id,
                new_leaf_id: target_leaf_id,
                editor_text: None,
                entries_to_summarize: Vec::new(),
                summary_from_id: String::new(),
                api_key_present: false,
            },
            super::super::tree::TreeSummaryChoice::NoSummary,
            None,
        );

        assert!(switched, "fast tree navigation should succeed");
        assert_eq!(app.model, "openai/gpt-4o");
        assert_eq!(app.model_entry.model.provider, "openai");
        assert_eq!(app.model_entry.model.id, "gpt-4o");
        assert!(
            app.status_message
                .as_deref()
                .is_some_and(|msg| msg.starts_with("Switched to ")),
            "status should still report the branch switch"
        );

        let shared = app
            .model_entry_shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(shared.model.provider, "openai");
        assert_eq!(shared.model.id, "gpt-4o");
        drop(shared);

        let agent_guard = runtime().block_on(async {
            asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.agent), &Cx::for_request())
                .await
                .expect("lock agent")
        });
        assert_eq!(agent_guard.provider().name(), "openai");
        assert_eq!(agent_guard.provider().model_id(), "gpt-4o");
        assert_eq!(
            agent_guard.stream_options().thinking_level,
            Some(crate::model::ThinkingLevel::Off)
        );
    }

    #[test]
    fn fast_tree_navigation_is_atomic_when_agent_is_busy() {
        let (mut app, _event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        let (session_id, current_leaf_id, target_leaf_id, session_before) =
            runtime().block_on(async {
                let cx = Cx::for_request();
                let mut session_guard =
                    asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &cx)
                        .await
                        .expect("lock session");
                let root_id = session_guard.append_message(crate::session::SessionMessage::User {
                    content: crate::model::UserContent::Text("root".to_string()),
                    timestamp: Some(0),
                });
                let current_leaf_id =
                    session_guard.append_message(crate::session::SessionMessage::User {
                        content: crate::model::UserContent::Text("current".to_string()),
                        timestamp: Some(0),
                    });
                assert!(session_guard.create_branch_from(&root_id));
                let target_leaf_id =
                    session_guard.append_message(crate::session::SessionMessage::User {
                        content: crate::model::UserContent::Text("target".to_string()),
                        timestamp: Some(0),
                    });
                assert!(session_guard.navigate_to(&current_leaf_id));
                (
                    session_guard.header.id.clone(),
                    Some(current_leaf_id),
                    Some(target_leaf_id),
                    serde_json::to_value(session_guard.to_messages_for_current_path())
                        .expect("serialize session history"),
                )
            });
        let ui_before = app
            .messages
            .iter()
            .map(|message| (message.role, message.content.clone()))
            .collect::<Vec<_>>();
        let agent = Arc::clone(&app.agent);
        let agent_guard = agent.try_lock().expect("lock agent");
        let agent_before =
            serde_json::to_value(agent_guard.messages()).expect("serialize agent history");

        app.save_enabled = false;
        let switched = app.start_tree_navigation(
            super::super::tree::PendingTreeNavigation {
                session_id,
                old_leaf_id: current_leaf_id.clone(),
                new_leaf_id: target_leaf_id,
                editor_text: None,
                entries_to_summarize: Vec::new(),
                summary_from_id: String::new(),
                api_key_present: false,
            },
            super::super::tree::TreeSummaryChoice::NoSummary,
            None,
        );

        assert!(
            !switched,
            "a busy Agent must reject the entire branch switch"
        );
        assert_eq!(app.status_message.as_deref(), Some("Agent busy; try again"));
        assert_eq!(
            serde_json::to_value(agent_guard.messages()).expect("serialize agent history"),
            agent_before
        );
        drop(agent_guard);
        let session_guard = app.session.try_lock().expect("lock session");
        assert_eq!(session_guard.leaf_id(), current_leaf_id.as_deref());
        assert_eq!(
            serde_json::to_value(session_guard.to_messages_for_current_path())
                .expect("serialize session history"),
            session_before
        );
        drop(session_guard);
        let ui_after = app
            .messages
            .iter()
            .map(|message| (message.role, message.content.clone()))
            .collect::<Vec<_>>();
        assert_eq!(ui_after, ui_before);
    }

    #[test]
    fn persisted_tree_navigation_save_failure_does_not_claim_success() {
        let (mut app, mut event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        app.save_enabled = true;
        app.extensions = None;
        let temp = tempfile::TempDir::new().expect("tempdir");
        let blocked_path = temp.path().join("blocked.jsonl");
        std::fs::create_dir(&blocked_path).expect("create directory at session path");

        let (session_id, current_leaf_id, target_leaf_id, session_before) =
            runtime().block_on(async {
                let cx = Cx::for_request();
                let mut session_guard =
                    asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &cx)
                        .await
                        .expect("lock session");
                let root_id = session_guard.append_message(crate::session::SessionMessage::User {
                    content: crate::model::UserContent::Text("root".to_string()),
                    timestamp: Some(0),
                });
                let current_leaf_id =
                    session_guard.append_message(crate::session::SessionMessage::User {
                        content: crate::model::UserContent::Text("current".to_string()),
                        timestamp: Some(0),
                    });
                assert!(session_guard.create_branch_from(&root_id));
                let target_leaf_id =
                    session_guard.append_message(crate::session::SessionMessage::User {
                        content: crate::model::UserContent::Text("target".to_string()),
                        timestamp: Some(0),
                    });
                assert!(session_guard.navigate_to(&current_leaf_id));
                session_guard.path = Some(blocked_path);
                (
                    session_guard.header.id.clone(),
                    Some(current_leaf_id),
                    Some(target_leaf_id),
                    serde_json::to_value(session_guard.to_messages_for_current_path())
                        .expect("serialize session history"),
                )
            });

        let switched = app.start_tree_navigation(
            super::super::tree::PendingTreeNavigation {
                session_id,
                old_leaf_id: current_leaf_id.clone(),
                new_leaf_id: target_leaf_id,
                editor_text: None,
                entries_to_summarize: Vec::new(),
                summary_from_id: String::new(),
                api_key_present: false,
            },
            super::super::tree::TreeSummaryChoice::NoSummary,
            None,
        );
        assert!(
            switched,
            "persistence-enabled navigation should be admitted then fail closed"
        );

        let error = runtime().block_on(async {
            let recv_cx = Cx::for_testing();
            let wait_for_error = async {
                loop {
                    match event_rx.recv(&recv_cx).await {
                        Ok(PiMsg::AgentError(message))
                            if message.contains("could not be confirmed") =>
                        {
                            break message;
                        }
                        Ok(PiMsg::ConversationReset { .. }) => {
                            break "unexpected ConversationReset".to_string();
                        }
                        Ok(_) => {}
                        Err(err) => break format!("event receive failed: {err}"),
                    }
                }
            };
            futures::pin_mut!(wait_for_error);
            asupersync::time::timeout(
                asupersync::time::wall_now(),
                std::time::Duration::from_secs(5),
                wait_for_error,
            )
            .await
            .expect("save-failure tree navigation should finish before timeout")
        });
        assert!(
            error.contains("could not be confirmed"),
            "unexpected terminal event: {error}"
        );

        let session_guard = app.session.try_lock().expect("lock session");
        assert_eq!(session_guard.leaf_id(), current_leaf_id.as_deref());
        assert_eq!(
            serde_json::to_value(session_guard.to_messages_for_current_path())
                .expect("serialize session history"),
            session_before
        );
        drop(session_guard);
        assert!(
            app.status_message
                .as_deref()
                .is_none_or(|msg| !msg.starts_with("Switched to ")),
            "UI must not claim a durable switch after a failed save"
        );
    }

    #[test]
    fn shake_compact_save_failure_does_not_claim_success() {
        let (mut app, mut event_rx) = build_test_app_with_provider(Arc::new(DummyProvider));
        app.save_enabled = true;
        app.extensions = None;
        app.config.compaction = Some(crate::config::CompactionSettings {
            enabled: Some(true),
            reserve_tokens: Some(128_000),
            keep_recent_tokens: Some(1),
            mode: None,
            ..Default::default()
        });
        let temp = tempfile::TempDir::new().expect("tempdir");
        let blocked_path = temp.path().join("blocked.jsonl");
        std::fs::create_dir(&blocked_path).expect("create directory at session path");

        let bulky = "history ".repeat(200);
        let expected_entries = runtime().block_on(async {
            let cx = Cx::for_request();
            let mut session_guard =
                asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &cx)
                    .await
                    .expect("lock session");
            for i in 0..4 {
                session_guard.append_message(crate::session::SessionMessage::User {
                    content: crate::model::UserContent::Text(format!("user-{i} {bulky}")),
                    timestamp: Some(i),
                });
                session_guard.append_message(crate::session::SessionMessage::Assistant {
                    message: AssistantMessage {
                        content: vec![ContentBlock::Text(TextContent::new(format!(
                            "assistant-{i} {bulky}"
                        )))],
                        api: "test".to_string(),
                        provider: "continue-probe".to_string(),
                        model: "continue-probe-model".to_string(),
                        usage: Usage::default(),
                        stop_reason: StopReason::Stop,
                        stop_details: None,
                        error_message: None,
                        timestamp: i,
                    },
                });
            }
            session_guard.path = Some(blocked_path);
            serde_json::to_value(&session_guard.entries).expect("serialize entries")
        });

        let _ = app.handle_slash_compact("shake");
        let terminal = runtime().block_on(async {
            let recv_cx = Cx::for_testing();
            let wait = async {
                loop {
                    match event_rx.recv(&recv_cx).await {
                        Ok(PiMsg::AgentError(message)) => break format!("error:{message}"),
                        Ok(PiMsg::ConversationReset { status, .. }) => {
                            break format!("reset:{status:?}");
                        }
                        Ok(PiMsg::System(message)) => break format!("system:{message}"),
                        Ok(_) => {}
                        Err(err) => break format!("event receive failed: {err}"),
                    }
                }
            };
            futures::pin_mut!(wait);
            asupersync::time::timeout(
                asupersync::time::wall_now(),
                std::time::Duration::from_secs(5),
                wait,
            )
            .await
            .expect("shake compaction should finish before timeout")
        });
        assert!(
            terminal.starts_with("error:") && terminal.contains("could not be confirmed"),
            "compaction save failure must not emit success: {terminal}"
        );

        let session_guard = app.session.try_lock().expect("lock session");
        assert_eq!(
            serde_json::to_value(&session_guard.entries).expect("serialize live entries"),
            expected_entries
        );
        assert!(
            !session_guard
                .entries
                .iter()
                .any(|entry| matches!(entry, crate::session::SessionEntry::Compaction(_))),
            "failed compaction must not land on the live session"
        );
    }

    #[test]
    fn empty_custom_overlay_frame_keeps_overlay_visible() {
        let mut app = build_test_app();
        let poll_request = ExtensionUiRequest::new(
            "req-poll",
            "custom",
            json!({ "title": "Snake", "overlayOptions": { "width": "75%" } }),
        )
        .with_extension_id(Some("snake".to_string()));
        app.handle_custom_extension_ui_request(poll_request);

        let frame_request =
            ExtensionUiRequest::new("req-frame", "setWidget", json!({ "title": "Snake" }))
                .with_extension_id(Some("snake".to_string()));
        app.apply_custom_overlay_widget_effect(&frame_request, Vec::new());

        let overlay = app
            .extension_custom_overlay
            .as_ref()
            .expect("empty frames should keep placeholder overlay active");
        assert_eq!(overlay.extension_id.as_deref(), Some("snake"));
        assert_eq!(overlay.title.as_deref(), Some("Snake"));
        assert!(
            overlay.lines.is_empty(),
            "empty frame should preserve the waiting-state overlay"
        );
        assert!(
            app.extension_custom_active,
            "empty frame must not silently deactivate custom UI input handling"
        );
    }

    #[test]
    fn custom_overlay_poll_without_title_preserves_existing_title() {
        let mut app = build_test_app();
        let initial_request = ExtensionUiRequest::new(
            "req-open",
            "custom",
            json!({ "title": "Snake", "overlay": true }),
        )
        .with_extension_id(Some("snake".to_string()));
        app.handle_custom_extension_ui_request(initial_request);

        let poll_request = ExtensionUiRequest::new(
            "req-poll",
            "custom",
            json!({ "mode": "poll", "widgetKey": "__pi_custom_overlay" }),
        )
        .with_extension_id(Some("snake".to_string()));
        app.handle_custom_extension_ui_request(poll_request);

        let overlay = app
            .extension_custom_overlay
            .as_ref()
            .expect("poll should keep custom overlay alive");
        assert_eq!(overlay.title.as_deref(), Some("Snake"));
        assert!(app.extension_custom_active);
    }

    #[test]
    fn custom_overlay_frame_without_title_preserves_existing_title() {
        let mut app = build_test_app();
        let poll_request = ExtensionUiRequest::new(
            "req-poll",
            "custom",
            json!({ "title": "Snake", "overlay": true }),
        )
        .with_extension_id(Some("snake".to_string()));
        app.handle_custom_extension_ui_request(poll_request);

        let frame_request =
            ExtensionUiRequest::new("req-frame", "setWidget", json!({ "lines": ["score: 1"] }))
                .with_extension_id(Some("snake".to_string()));
        app.apply_custom_overlay_widget_effect(&frame_request, vec!["score: 1".to_string()]);

        let overlay = app
            .extension_custom_overlay
            .as_ref()
            .expect("frame update should keep custom overlay alive");
        assert_eq!(overlay.title.as_deref(), Some("Snake"));
        assert_eq!(overlay.lines, vec!["score: 1".to_string()]);
    }

    #[test]
    fn clear_custom_overlay_frame_still_deactivates_overlay() {
        let mut app = build_test_app();
        let poll_request = ExtensionUiRequest::new("req-poll", "custom", json!({}))
            .with_extension_id(Some("snake".to_string()));
        app.handle_custom_extension_ui_request(poll_request);
        assert!(app.extension_custom_overlay.is_some());
        assert!(app.extension_custom_active);

        let clear_request =
            ExtensionUiRequest::new("req-clear", "setWidget", json!({ "clear": true }))
                .with_extension_id(Some("snake".to_string()));
        app.apply_custom_overlay_widget_effect(&clear_request, Vec::new());

        assert!(app.extension_custom_overlay.is_none());
        assert!(!app.extension_custom_active);
        assert!(app.extension_custom_key_queue.is_empty());
    }

    #[test]
    fn custom_overlay_reduces_conversation_height_budget() {
        let mut app = build_test_app();
        app.term_height = 24;

        let idle_height = app.view_effective_conversation_height();

        app.extension_custom_overlay = Some(ExtensionCustomOverlay {
            extension_id: Some("snake".to_string()),
            title: Some("Snake".to_string()),
            lines: vec![
                "score: 1".to_string(),
                "score: 2".to_string(),
                "score: 3".to_string(),
                "score: 4".to_string(),
                "score: 5".to_string(),
                "score: 6".to_string(),
            ],
        });

        assert!(
            !app.editor_input_is_available(),
            "custom overlays should hide the normal editor input"
        );
        assert!(
            app.view_effective_conversation_height() < idle_height,
            "custom overlay rows must shrink the conversation viewport budget"
        );
    }

    #[test]
    fn capability_prompt_takes_key_priority_over_custom_overlay() {
        let mut app = build_test_app();
        let poll_request = ExtensionUiRequest::new(
            "req-poll",
            "custom",
            json!({ "title": "Snake", "overlay": true }),
        )
        .with_extension_id(Some("snake".to_string()));
        app.handle_custom_extension_ui_request(poll_request);

        let capability_request = ExtensionUiRequest::new_capability_prompt(
            "req-cap",
            "snake",
            "exec",
            json!({
                "extension_id": "snake",
                "capability": "exec",
                "message": "Needs shell access",
            }),
        );
        app.capability_prompt = Some(CapabilityPromptOverlay::from_request(capability_request));

        let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Right)));

        let prompt = app
            .capability_prompt
            .as_ref()
            .expect("capability prompt should remain active");
        assert_eq!(
            prompt.focused, 1,
            "Right arrow should move capability prompt focus instead of being swallowed by the custom overlay"
        );
        assert!(
            app.extension_custom_key_queue.is_empty(),
            "modal prompt keys must not leak into the custom overlay key queue"
        );
    }

    // ===== bd-yllbn: capability prompt FIFO / generation / expiry semantics =====

    fn capability_request(id: &str, extension_id: &str, capability: &str) -> ExtensionUiRequest {
        let mut request = ExtensionUiRequest::new_capability_prompt(
            id,
            extension_id,
            capability,
            json!({
                "extension_id": extension_id,
                "capability": capability,
                "message": "bd-yllbn probe",
                "timeout_ms": 1_000_u64,
            }),
        )
        .with_timeout_ms(1_000);
        // Production requests bind at manager admission. These state-machine
        // fixtures inject PiMsg directly, so bind at the equivalent seam.
        request.bind_deadline(std::time::Instant::now());
        request
    }

    fn active_capability(app: &PiApp) -> Option<(String, u64, u64)> {
        app.capability_prompt.as_ref().map(|prompt| {
            (
                prompt.request.id.clone(),
                prompt.generation,
                prompt.timer_generation(),
            )
        })
    }

    fn force_capability_deadline_elapsed(app: &mut PiApp, id: &str) {
        let elapsed = std::time::Instant::now();
        if let Some(prompt) = app
            .capability_prompt
            .as_mut()
            .filter(|prompt| prompt.request.id == id)
        {
            prompt.expires_at = Some(elapsed);
            return;
        }
        app.capability_prompt_queue
            .iter_mut()
            .find(|prompt| prompt.request.id == id)
            .expect("capability prompt fixture must exist")
            .expires_at = Some(elapsed);
    }

    #[test]
    fn capability_prompts_queue_fifo_and_resolve_in_order() {
        let mut app = build_test_app();

        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
            "r1", "ext-a", "exec",
        )));
        let (first_id, first_gen, first_timer_gen) =
            active_capability(&app).expect("first request activates");
        assert_eq!(first_id, "r1");
        assert!(app.capability_prompt_queue.is_empty());

        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
            "r2", "ext-b", "http",
        )));
        let unchanged = active_capability(&app).expect("active survives arrival");
        assert_eq!(
            unchanged,
            (first_id.clone(), first_gen, first_timer_gen),
            "a second concurrent request must never overwrite the active overlay"
        );
        assert_eq!(app.capability_prompt_queue.len(), 1);
        assert_eq!(
            app.capability_prompt_queue
                .front()
                .expect("queued prompt")
                .request
                .id,
            "r2"
        );

        // Only the exact (id, generation) identity resolves the live prompt;
        // resolution promotes the FIFO successor and schedules its wake.
        force_capability_deadline_elapsed(&mut app, &first_id);
        let cmd = app.handle_pi_message(PiMsg::CapabilityPromptTick {
            id: first_id.clone(),
            generation: first_gen,
            timer_generation: first_timer_gen,
        });
        assert!(
            cmd.is_some(),
            "successor activation must schedule its own expiry wake"
        );
        let (second_id, second_gen, second_timer_gen) =
            active_capability(&app).expect("successor activates");
        assert_eq!(second_id, "r2");
        assert_ne!(second_gen, first_gen, "generations are unique per request");
        assert!(app.capability_prompt_queue.is_empty());

        // Stale replay of the resolved identity must be ignored outright...
        assert!(
            app.handle_pi_message(PiMsg::CapabilityPromptTick {
                id: first_id,
                generation: first_gen,
                timer_generation: first_timer_gen,
            })
            .is_none()
        );
        // ...as must a foreign id wearing a live generation.
        assert!(
            app.handle_pi_message(PiMsg::CapabilityPromptTick {
                id: "zzz-unknown".to_string(),
                generation: second_gen,
                timer_generation: second_timer_gen,
            })
            .is_none()
        );
        let survived = active_capability(&app).expect("live prompt untouched by stale wakes");
        assert_eq!(survived, (second_id.clone(), second_gen, second_timer_gen));

        // Correct final resolution empties everything; no successor exists.
        force_capability_deadline_elapsed(&mut app, &second_id);
        let tail_cmd = app.handle_pi_message(PiMsg::CapabilityPromptTick {
            id: second_id,
            generation: second_gen,
            timer_generation: second_timer_gen,
        });
        assert!(tail_cmd.is_none());
        assert!(active_capability(&app).is_none());
        assert!(app.capability_prompt_queue.is_empty());
    }

    #[test]
    fn timed_out_first_manager_prompt_auto_denies_and_promotes_second() {
        let mut app = build_test_app();
        let manager = crate::extensions::ExtensionManager::new();
        let (ui_tx, mut ui_rx) = asupersync::channel::mpsc::channel(4);
        manager.set_ui_sender(ui_tx);
        app.extensions = Some(manager.clone());

        let mut first_attempt = Box::pin(manager.request_ui(capability_request(
            "timeout-first",
            "ext-timeout",
            "exec",
        )));
        let first_request = runtime().block_on(async {
            assert!(futures::poll!(first_attempt.as_mut()).is_pending());
            let cx = Cx::for_request();
            ui_rx.recv(&cx).await.expect("first prompt reaches TUI")
        });
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(first_request));

        let mut second_attempt = Box::pin(manager.request_ui(capability_request(
            "timeout-second",
            "ext-timeout",
            "http",
        )));
        let second_request = runtime().block_on(async {
            assert!(futures::poll!(second_attempt.as_mut()).is_pending());
            let cx = Cx::for_request();
            ui_rx.recv(&cx).await.expect("second prompt reaches TUI")
        });
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(second_request));

        force_capability_deadline_elapsed(&mut app, "timeout-first");
        let (_, prompt_generation, timer_generation) =
            active_capability(&app).expect("first prompt remains active");
        let successor_wake = app.handle_pi_message(PiMsg::CapabilityPromptTick {
            id: "timeout-first".to_string(),
            generation: prompt_generation,
            timer_generation,
        });

        let first_response = runtime()
            .block_on(first_attempt)
            .expect("auto-deny responds through manager")
            .expect("capability prompt expects a response");
        assert_eq!(
            first_response.value,
            Some(json!({
                "allow": false,
                "persist": false,
                "remember": false,
                "reason": "auto_deny",
            }))
        );
        assert!(!first_response.cancelled);
        assert!(!manager.ui_request_is_pending("timeout-first"));
        assert!(
            successor_wake.is_some(),
            "second prompt owns the active tick"
        );
        assert_eq!(
            active_capability(&app).map(|active| active.0),
            Some("timeout-second".to_string())
        );

        let _ = app.handle_capability_prompt_key(&KeyMsg::from_type(KeyType::Esc));
        let second_response = runtime()
            .block_on(second_attempt)
            .expect("Escape responds through manager")
            .expect("capability prompt expects a response");
        assert!(second_response.cancelled);
        assert!(!manager.ui_request_is_pending("timeout-second"));
        assert!(app.capability_prompt.is_none());
        assert!(app.capability_prompt_queue.is_empty());
    }

    #[test]
    fn cancelled_hostcall_dismisses_its_overlay_and_promotes_the_live_successor() {
        let mut app = build_test_app();
        let manager = crate::extensions::ExtensionManager::new();
        let (ui_tx, mut ui_rx) = asupersync::channel::mpsc::channel(4);
        manager.set_ui_sender(ui_tx);
        app.extensions = Some(manager.clone());

        let mut first_attempt =
            Box::pin(manager.request_ui(capability_request("orphan-first", "ext-orphan", "exec")));
        let first_request = runtime().block_on(async {
            assert!(futures::poll!(first_attempt.as_mut()).is_pending());
            let cx = Cx::for_request();
            ui_rx.recv(&cx).await.expect("first prompt reaches TUI")
        });
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(first_request));
        let mut second_attempt =
            Box::pin(manager.request_ui(capability_request("orphan-second", "ext-orphan", "http")));
        let second_request = runtime().block_on(async {
            assert!(futures::poll!(second_attempt.as_mut()).is_pending());
            let cx = Cx::for_request();
            ui_rx.recv(&cx).await.expect("second prompt reaches TUI")
        });
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(second_request));
        let (id, generation, timer_generation) =
            active_capability(&app).expect("first prompt is active");
        assert_eq!(id, "orphan-first");

        // The extension side gives up (command deadline, cancellation): the
        // future is dropped and the manager releases its pending entry.
        drop(first_attempt);
        assert!(!manager.ui_request_is_pending("orphan-first"));

        let successor_wake = app.handle_pi_message(PiMsg::CapabilityPromptTick {
            id,
            generation,
            timer_generation,
        });
        assert!(
            successor_wake.is_some(),
            "the live successor owns the active tick"
        );
        assert_eq!(
            active_capability(&app).map(|active| active.0),
            Some("orphan-second".to_string()),
            "an orphaned overlay must not keep blocking the queue"
        );
        assert!(manager.ui_request_is_pending("orphan-second"));
        drop(second_attempt);
    }

    #[test]
    fn capability_prompt_queue_bound_denies_excess_fail_closed() {
        let mut app = build_test_app();
        let total = PiApp::MAX_CAPABILITY_PROMPT_QUEUE + 3;
        for i in 0..total {
            let id = format!("cap-{i:02}");
            let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
                &id,
                "ext-flood",
                "exec",
            )));
        }

        // The bound holds exactly; ordering of admitted prompts is FIFO.
        assert_eq!(
            app.capability_prompt_queue.len(),
            PiApp::MAX_CAPABILITY_PROMPT_QUEUE
        );
        assert_eq!(
            app.capability_prompt
                .as_ref()
                .map(|prompt| prompt.request.id.as_str()),
            Some("cap-00")
        );
        for (slot, expected) in (1..=PiApp::MAX_CAPABILITY_PROMPT_QUEUE).enumerate() {
            let want = format!("cap-{expected:02}");
            let got = app
                .capability_prompt_queue
                .get(slot)
                .map(|prompt| prompt.request.id.clone())
                .unwrap_or_default();
            assert_eq!(got, want);
        }
        // Admitted identities are exactly active (00) + FIFO (01..=MAX);
        // everything beyond that bound was denied on arrival.
        for i in PiApp::MAX_CAPABILITY_PROMPT_QUEUE + 1..total {
            let id = format!("cap-{i:02}");
            assert!(
                app.capability_prompt_queue
                    .iter()
                    .all(|prompt| prompt.request.id != id)
            );
        }
    }

    #[test]
    fn conversation_reset_drains_prompts_fail_closed_without_permissions() {
        let mut app = build_test_app();
        let manager = crate::extensions::ExtensionManager::new();
        let (ui_tx, mut ui_rx) = asupersync::channel::mpsc::channel(4);
        manager.set_ui_sender(ui_tx);
        app.extensions = Some(manager.clone());

        let requests = [
            capability_request("d1", "ext-d", "http"),
            capability_request("d2", "ext-d", "exec"),
            capability_request("d3", "ext-e", "exec"),
        ];
        let mut attempts = Vec::new();
        let mut wakes = Vec::new();
        for request in requests {
            let mut attempt = Box::pin(manager.request_ui(request));
            let delivered = runtime().block_on(async {
                assert!(futures::poll!(attempt.as_mut()).is_pending());
                let cx = Cx::for_request();
                ui_rx
                    .recv(&cx)
                    .await
                    .expect("manager publishes capability prompt")
            });
            assert!(manager.ui_request_is_pending(&delivered.id));
            wakes.push(
                app.handle_pi_message(PiMsg::ExtensionUiRequest(delivered))
                    .expect("bounded prompt schedules a cancellable wake"),
            );
            attempts.push(attempt);
        }
        assert!(active_capability(&app).is_some());
        assert_eq!(app.capability_prompt_queue.len(), 2);
        let session_id = app
            .session
            .try_lock()
            .expect("lock session")
            .header
            .id
            .clone();

        app.handle_pi_message(PiMsg::ConversationReset {
            session_id,
            messages: Vec::new(),
            usage: Usage::default(),
            status: Some("session reset".to_string()),
        });

        assert!(
            active_capability(&app).is_none(),
            "session reset clears the active prompt"
        );
        assert!(
            app.capability_prompt_queue.is_empty(),
            "and the entire FIFO"
        );
        for (id, attempt) in ["d1", "d2", "d3"].into_iter().zip(attempts) {
            let response = runtime()
                .block_on(attempt)
                .expect("reset delivers a typed response")
                .expect("capability prompts expect a response");
            assert_eq!(response.id, id);
            assert_eq!(response.value, Some(Value::Bool(false)));
            assert!(response.cancelled);
            assert!(!manager.ui_request_is_pending(id));
        }
        for wake in wakes {
            assert!(
                wake.execute().is_none(),
                "session reset must interrupt every outstanding timer command"
            );
        }
    }

    #[test]
    fn live_queued_tick_rearms_once_with_a_fresh_timer_epoch() {
        let mut app = build_test_app();
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
            "active", "ext-a", "exec",
        )));
        let active_before = active_capability(&app).expect("first prompt activates");
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
            "queued", "ext-b", "http",
        )));
        let queued = app
            .capability_prompt_queue
            .front_mut()
            .expect("second prompt queues");
        queued.expires_at = Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
        let prompt_generation = queued.generation;
        let timer_generation = queued.timer_generation();

        let next_waiter = app.handle_pi_message(PiMsg::CapabilityPromptTick {
            id: "queued".to_string(),
            generation: prompt_generation,
            timer_generation,
        });

        assert!(
            next_waiter.is_some(),
            "a premature queued wake must retain the absolute-deadline waiter"
        );
        assert_eq!(active_capability(&app), Some(active_before));
        let rearmed = app
            .capability_prompt_queue
            .front()
            .expect("queued prompt remains queued");
        assert_eq!(rearmed.generation, prompt_generation);
        assert_ne!(rearmed.timer_generation(), timer_generation);
        assert!(
            app.handle_pi_message(PiMsg::CapabilityPromptTick {
                id: "queued".to_string(),
                generation: prompt_generation,
                timer_generation,
            })
            .is_none(),
            "a duplicate of the delivered queued tick cannot fork a waiter chain"
        );
        assert_eq!(app.capability_prompt_queue.len(), 1);
    }

    /// bd-yllbn reopen audit: a queued prompt's budget elapses on its own
    /// clock. With an UNBUDGETED active prompt blocking the slot, the queued
    /// item must still resolve at its own deadline without touching — or
    /// promoting past — anything else in the queue.
    #[test]
    fn queued_prompt_expires_independently_of_unbudgeted_active() {
        let mut app = build_test_app();

        // An embedder-sourced confirm carries NO timeout: unbudgeted active.
        let unbudgeted = ExtensionUiRequest::new_capability_prompt(
            "r0",
            "ext-embed",
            "exec",
            json!({
                "extension_id": "ext-embed",
                "capability": "exec",
                "message": "no deadline supplied"
            }),
        );
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(unbudgeted));
        let active_before = active_capability(&app).expect("unbudgeted r0 activates");
        assert!(
            app.capability_prompt
                .as_ref()
                .expect("active")
                .expires_at
                .is_none(),
            "fixture sanity: r0 really is unbudgeted"
        );

        // Budgeted successor arrives and queues; enqueue must schedule its
        // own independent wake now (the audited stranding gap).
        let wake = app.handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
            "r2", "ext-b", "http",
        )));
        assert!(
            wake.is_some(),
            "queued bounded prompts schedule their own expiry wake"
        );

        // Its deadline passes while r0 lingers: resolve r2 by identity only.
        force_capability_deadline_elapsed(&mut app, "r2");
        let queued = app
            .capability_prompt_queue
            .front()
            .expect("r2 still queued");
        let queued_generation = queued.generation;
        let queued_timer_generation = queued.timer_generation();
        let expired_wake = app.handle_pi_message(PiMsg::CapabilityPromptTick {
            id: "r2".to_string(),
            generation: queued_generation,
            timer_generation: queued_timer_generation,
        });
        assert!(
            expired_wake.is_none(),
            "queue-path resolution never promotes or schedules anything"
        );
        assert_eq!(
            active_capability(&app),
            Some(active_before),
            "the unbudgeted active overlay is untouched by another prompt's expiry"
        );
        assert!(
            app.capability_prompt_queue.is_empty(),
            "r2 alone was denied"
        );

        // A replay of the same identity after removal is inert (stale guard).
        assert!(
            app.handle_pi_message(PiMsg::CapabilityPromptTick {
                id: "r2".to_string(),
                generation: u64::MAX,
                timer_generation: u64::MAX,
            })
            .is_none()
        );
    }

    /// Unbudgeted arrivals activate without scheduling any timer; their wake
    /// machinery stays fully dormant so no spurious auto-deny can fire.
    #[test]
    fn unbudgeted_prompt_schedules_no_expiry_wake() {
        let mut app = build_test_app();
        let unbudgeted = ExtensionUiRequest::new_capability_prompt(
            "u1",
            "ext-e",
            "http",
            json!({
                "extension_id": "ext-e",
                "capability": "http",
                "message": "no deadline"
            }),
        );

        let wake = app.handle_pi_message(PiMsg::ExtensionUiRequest(unbudgeted));
        assert!(wake.is_none(), "no timeout means no timer");
        assert!(
            app.capability_prompt
                .as_ref()
                .and_then(|prompt| prompt.expires_at)
                .is_none()
        );
    }

    #[test]
    fn capability_prompt_tick_repaints_before_expiry_without_resolving() {
        let mut app = build_test_app();
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
            "tick-1", "ext-tick", "exec",
        )));
        app.capability_prompt
            .as_mut()
            .expect("prompt activates")
            .expires_at = Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
        let (id, generation, timer_generation) = active_capability(&app).expect("prompt activates");

        let next_tick = app.handle_pi_message(PiMsg::CapabilityPromptTick {
            id: id.clone(),
            generation,
            timer_generation,
        });

        assert!(
            next_tick.is_some(),
            "a live prompt schedules its next repaint"
        );
        let rearmed = active_capability(&app).expect("prompt remains active");
        assert_eq!(rearmed.0, id);
        assert_eq!(rearmed.1, generation);
        assert_ne!(
            rearmed.2, timer_generation,
            "each periodic waiter must own a fresh timer epoch"
        );
        assert!(
            app.handle_pi_message(PiMsg::CapabilityPromptTick {
                id: rearmed.0,
                generation,
                timer_generation,
            })
            .is_none(),
            "a duplicate of the delivered tick cannot fork a waiter chain"
        );
    }

    #[test]
    fn capability_prompt_render_countdown_visibly_decreases_without_input() {
        let mut app = build_test_app();
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
            "render-tick",
            "ext-tick",
            "exec",
        )));
        let base = std::time::Instant::now();
        let prompt = app.capability_prompt.as_mut().expect("prompt activates");
        prompt.expires_at = Some(base + std::time::Duration::from_nanos(1));
        assert_eq!(prompt.remaining_secs(base), Some(1));
        prompt.expires_at = Some(base + std::time::Duration::from_secs(1));
        assert_eq!(prompt.remaining_secs(base), Some(1));
        prompt.expires_at =
            Some(base + std::time::Duration::from_secs(1) + std::time::Duration::from_nanos(1));
        assert_eq!(prompt.remaining_secs(base), Some(2));
        prompt.expires_at = Some(base + std::time::Duration::from_secs(2));
        let prompt = app
            .capability_prompt
            .as_ref()
            .expect("prompt remains active");

        let initial = app.render_capability_prompt_at(prompt, 0, base);
        let next =
            app.render_capability_prompt_at(prompt, 0, base + std::time::Duration::from_secs(1));

        assert!(initial.contains("Auto-deny in 2s"), "{initial}");
        assert!(next.contains("Auto-deny in 1s"), "{next}");
        assert_ne!(initial, next, "a timer tick must produce a changed frame");
    }

    #[test]
    fn promoting_queued_prompt_cancels_and_invalidates_queued_timer() {
        let mut app = build_test_app();
        let _ = app.handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
            "active", "ext-a", "exec",
        )));
        let queued_wake = app
            .handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
                "queued", "ext-b", "http",
            )))
            .expect("queued bounded prompt owns a deadline waiter");
        let queued = app
            .capability_prompt_queue
            .front()
            .expect("queued prompt retained");
        let stale_prompt_generation = queued.generation;
        let stale_timer_generation = queued.timer_generation();

        let _ = app.handle_capability_prompt_key(&KeyMsg::from_type(KeyType::Enter));
        let promoted = active_capability(&app).expect("queued prompt promotes");
        assert_eq!(promoted.0, "queued");
        assert_ne!(promoted.2, stale_timer_generation);
        assert!(
            queued_wake.execute().is_none(),
            "promotion must interrupt the queued deadline waiter"
        );
        assert!(
            app.handle_pi_message(PiMsg::CapabilityPromptTick {
                id: "queued".to_string(),
                generation: stale_prompt_generation,
                timer_generation: stale_timer_generation,
            })
            .is_none(),
            "an already-enqueued queued-era wake cannot rearm the active timer"
        );
        assert_eq!(active_capability(&app), Some(promoted));
    }

    #[test]
    fn resolving_capability_prompt_cancels_outstanding_tick_command() {
        let mut app = build_test_app();
        let wake = app
            .handle_pi_message(PiMsg::ExtensionUiRequest(capability_request(
                "cancel-tick",
                "ext-tick",
                "exec",
            )))
            .expect("bounded prompt schedules a wake");

        let _ = app.handle_capability_prompt_key(&KeyMsg::from_type(KeyType::Enter));

        assert!(app.capability_prompt.is_none());
        assert!(
            wake.execute().is_none(),
            "the cancelled command must exit without publishing a stale tick"
        );
    }

    struct CountingProvider {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Provider for CountingProvider {
        fn name(&self) -> &'static str {
            "counting"
        }

        fn api(&self) -> &'static str {
            "counting"
        }

        fn model_id(&self) -> &'static str {
            "counting-model"
        }

        async fn stream(
            &self,
            _context: &Context<'_>,
            _options: &StreamOptions,
        ) -> crate::error::Result<
            Pin<Box<dyn futures::Stream<Item = crate::error::Result<StreamEvent>> + Send>>,
        > {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::pin(stream::empty()))
        }
    }

    fn session_user(text: &str) -> crate::session::SessionMessage {
        crate::session::SessionMessage::User {
            content: crate::model::UserContent::Text(text.to_string()),
            timestamp: Some(0),
        }
    }

    fn session_assistant(text: &str) -> crate::session::SessionMessage {
        crate::session::SessionMessage::from(crate::model::Message::Assistant(Arc::new(
            AssistantMessage {
                content: vec![ContentBlock::Text(TextContent::new(text))],
                ..Default::default()
            },
        )))
    }

    fn seed_linear_retry_turn(app: &PiApp) -> (String, String, String) {
        runtime().block_on(async {
            let cx = Cx::for_request();
            let mut session_guard =
                asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &cx)
                    .await
                    .expect("lock session");
            session_guard.append_message(session_user("first question"));
            let first_answer = session_guard.append_message(session_assistant("first answer"));
            let abandoned = session_guard.append_message(session_user("second question"));
            session_guard.append_message(session_assistant("second answer"));
            let messages = session_guard.to_messages_for_current_path();
            let session_id = session_guard.header.id.clone();
            drop(session_guard);
            let mut agent_guard =
                asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.agent), &cx)
                    .await
                    .expect("lock agent");
            agent_guard.replace_messages(messages);
            (first_answer, abandoned, session_id)
        })
    }

    fn wait_for_retry_terminal(event_rx: &mut mpsc::Receiver<PiMsg>) -> PiMsg {
        runtime().block_on(async {
            let recv_cx = Cx::for_testing();
            let wait = async {
                loop {
                    match event_rx.recv(&recv_cx).await {
                        Ok(
                            msg @ (PiMsg::RetryContentCommitted { .. }
                            | PiMsg::AgentError(_)
                            | PiMsg::System(_)),
                        ) => break msg,
                        Ok(_) => {}
                        Err(err) => panic!("retry event receive failed: {err}"),
                    }
                }
            };
            futures::pin_mut!(wait);
            asupersync::time::timeout(
                asupersync::time::wall_now(),
                std::time::Duration::from_secs(5),
                wait,
            )
            .await
            .expect("retry should emit a terminal event before timeout")
        })
    }

    #[test]
    fn slash_retry_via_submit_message_commits_sibling_parent_without_reparse() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(CountingProvider {
            calls: Arc::clone(&calls),
        });
        let (mut app, mut event_rx) = build_test_app_with_provider(provider);
        app.save_enabled = false;
        app.extensions = None;
        let (first_answer, abandoned, session_id) = seed_linear_retry_turn(&app);
        let (ui_messages, usage) = {
            let session_guard = app.session.try_lock().expect("lock session");
            crate::interactive::conversation_from_session(&session_guard)
        };
        app.messages = ui_messages;
        app.total_usage = usage;

        let _ = app.submit_message("/retry");
        let terminal = wait_for_retry_terminal(&mut event_rx);
        let PiMsg::RetryContentCommitted {
            session_id: committed_id,
            content,
            ..
        } = terminal.clone()
        else {
            panic!("expected RetryCommitted, got {terminal:?}");
        };
        assert_eq!(committed_id, session_id);
        assert!(matches!(content, UserContent::Text(text) if text == "second question"));

        {
            let session_guard = app.session.try_lock().expect("lock session");
            assert_eq!(session_guard.leaf_id(), Some(first_answer.as_str()));
            let abandoned_on_path = session_guard
                .entries_for_current_path()
                .iter()
                .any(|entry| entry.base().id.as_ref() == Some(&abandoned));
            assert!(!abandoned_on_path);
            assert!(session_guard.get_entry(&abandoned).is_some());
        }

        let _ = app.handle_pi_message(terminal);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while calls.load(std::sync::atomic::Ordering::SeqCst) == 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            app.messages
                .iter()
                .any(|message| message.content.contains("second question")),
            "UI should show the retried prompt; status={:?} state={:?} calls={}",
            app.status_message,
            app.agent_state,
            calls.load(std::sync::atomic::Ordering::SeqCst)
        );
        assert!(
            app.messages
                .iter()
                .all(|message| !message.content.contains("second answer")),
            "UI must drop the abandoned assistant turn: {:?}",
            app.messages
                .iter()
                .map(|message| &message.content)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn slash_retry_refuses_pending_input_without_touching_session_or_provider() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(CountingProvider {
            calls: Arc::clone(&calls),
        });
        let (mut app, mut event_rx) = build_test_app_with_provider(provider);
        app.save_enabled = false;
        let (_first_answer, _abandoned, _session_id) = seed_linear_retry_turn(&app);
        let leaf_before = app
            .session
            .try_lock()
            .expect("lock session")
            .leaf_id()
            .map(str::to_string);
        app.pending_inputs
            .push_back(PendingInput::Text("queued".to_string()));
        let _ = app.submit_message("/retry");
        assert!(
            app.status_message
                .as_deref()
                .is_some_and(|message| message.contains("Queued input")),
            "pending input must refuse retry: {:?}",
            app.status_message
        );
        assert_eq!(
            app.session
                .try_lock()
                .expect("lock session")
                .leaf_id()
                .map(str::to_string),
            leaf_before
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn slash_retry_replays_native_blocks_as_a_sibling_without_reparsing() {
        let signed = ContentBlock::Text(TextContent {
            text: "/new".into(),
            text_signature: Some("original signature".into()),
        });
        for blocks in [
            vec![signed.clone()],
            vec![
                signed,
                ContentBlock::Image(ImageContent {
                    data: "aW1hZ2U=".into(),
                    mime_type: "image/png".into(),
                }),
                ContentBlock::Text(TextContent::new("after the image")),
            ],
        ] {
            let state = Arc::new(ContinueProbeState::default());
            let (mut app, mut receiver) =
                build_test_app_with_provider(Arc::new(ContinueProbeProvider {
                    state: Arc::clone(&state),
                }));
            let (parent, abandoned, session_id) = {
                let mut vision = app.model_entry.clone();
                vision.model.input.push(InputType::Image);
                app.agent
                    .try_lock()
                    .unwrap()
                    .handle
                    .session_mut()
                    .set_model_registry(crate::models::ModelRegistry::from_entries_for_tests(
                        vec![vision],
                    ));
                let mut session = app.session.try_lock().unwrap();
                session.set_model_header(
                    Some(app.model_entry.model.provider.clone()),
                    Some(app.model_entry.model.id.clone()),
                    Some(crate::model::ThinkingLevel::Off.to_string()),
                );
                let parent = session.append_message(session_user("older prompt"));
                let abandoned = session.append_message(crate::session::SessionMessage::User {
                    content: UserContent::Blocks(blocks.clone()),
                    timestamp: Some(0),
                });
                session.append_message(session_assistant("abandoned answer"));
                (parent, abandoned, session.header.id.clone())
            };

            let _ = app.submit_message("/retry");
            let terminal = wait_for_retry_terminal(&mut receiver);
            assert!(matches!(
                &terminal,
                PiMsg::RetryContentCommitted { content: UserContent::Blocks(stored), .. }
                    if stored == &blocks
            ));
            // A busy store delays the reset and its native replay together.
            let store = Arc::clone(&app.session);
            let held = store.try_lock().unwrap();
            let delayed = app
                .handle_pi_message(terminal)
                .expect("retry completion must survive lock contention")
                .execute()
                .unwrap()
                .downcast::<PiMsg>()
                .unwrap();
            assert!(matches!(&delayed, PiMsg::SessionEventRetry { event, .. }
                if matches!(event.as_ref(), PiMsg::RetryContentCommitted {
                    content: UserContent::Blocks(stored), ..
                } if stored == &blocks)));
            assert_eq!(state.calls.load(Ordering::SeqCst), 0);
            drop(held);
            let _ = app.handle_pi_message(delayed);
            let events = drive_turn(&mut app, &mut receiver);
            assert!(matches!(
                events.last(),
                Some(PiMsg::AgentDone {
                    stop_reason: StopReason::Stop,
                    ..
                })
            ));
            assert_eq!(state.calls.load(Ordering::SeqCst), 1);
            assert!(app.agent.try_lock().unwrap().model_accepts_images());
            let session = app.session.try_lock().unwrap();
            assert_eq!(session.header.id, session_id);
            assert!(session.get_entry(&abandoned).is_some());
            let path = session.entries_for_current_path();
            let replay = path
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    crate::session::SessionEntry::Message(entry) => match &entry.message {
                        crate::session::SessionMessage::User { content, .. } => {
                            Some((&entry.base, content))
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .expect("retried user entry");
            assert!(matches!(replay.1, UserContent::Blocks(stored) if stored == &blocks));
            assert_ne!(replay.0.id.as_deref(), Some(abandoned.as_str()));
            assert_eq!(replay.0.parent_id.as_deref(), Some(parent.as_str()));
        }
    }

    #[test]
    fn slash_retry_refuses_invalid_native_blocks_without_rewinding() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(CountingProvider {
            calls: Arc::clone(&calls),
        });
        let (mut app, mut event_rx) = build_test_app_with_provider(provider);
        app.save_enabled = false;
        runtime().block_on(async {
            let cx = Cx::for_request();
            let mut session_guard =
                asupersync::sync::OwnedMutexGuard::lock(Arc::clone(&app.session), &cx)
                    .await
                    .expect("lock session");
            session_guard.append_message(session_user("older prompt"));
            session_guard.append_message(crate::session::SessionMessage::User {
                content: UserContent::Blocks(Vec::new()),
                timestamp: Some(0),
            });
        });
        let leaf_before = app
            .session
            .try_lock()
            .expect("lock session")
            .leaf_id()
            .map(str::to_string);
        let _ = app.submit_message("/retry");
        let terminal = wait_for_retry_terminal(&mut event_rx);
        assert!(
            matches!(terminal, PiMsg::AgentError(ref error) if error.contains("PI_INPUT_CONTENT"))
        );
        assert_eq!(
            app.session
                .try_lock()
                .expect("lock session")
                .leaf_id()
                .map(str::to_string),
            leaf_before
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn slash_retry_save_failure_leaves_session_and_ui_untouched() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(CountingProvider {
            calls: Arc::clone(&calls),
        });
        let (mut app, mut event_rx) = build_test_app_with_provider(provider);
        app.save_enabled = true;
        app.extensions = None;
        let temp = tempfile::TempDir::new().expect("tempdir");
        let blocked_path = temp.path().join("blocked.jsonl");
        std::fs::create_dir(&blocked_path).expect("create directory at session path");
        let (first_answer, abandoned, _session_id) = seed_linear_retry_turn(&app);
        let (leaf_before, entries_before) = {
            let mut session_guard = app.session.try_lock().expect("lock session");
            session_guard.path = Some(blocked_path);
            (
                session_guard.leaf_id().map(str::to_string),
                serde_json::to_value(&session_guard.entries).expect("serialize"),
            )
        };
        let ui_before = app.messages.clone();

        let _ = app.submit_message("/retry");
        let terminal = wait_for_retry_terminal(&mut event_rx);
        assert!(
            matches!(terminal, PiMsg::AgentError(ref message) if message.contains("could not be confirmed")),
            "save failure must be terminal: {terminal:?}"
        );
        let _ = app.handle_pi_message(terminal);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let session_guard = app.session.try_lock().expect("lock session");
        assert_eq!(session_guard.leaf_id().map(str::to_string), leaf_before);
        assert_eq!(
            serde_json::to_value(&session_guard.entries).expect("serialize live"),
            entries_before
        );
        assert_eq!(session_guard.leaf_id(), leaf_before.as_deref());
        assert!(session_guard.get_entry(&abandoned).is_some());
        assert!(session_guard.get_entry(&first_answer).is_some());
        assert!(
            app.messages.iter().any(|message| {
                message.content.contains("could not be confirmed")
                    || message.content.contains("Retry")
            }),
            "save failure must surface one terminal UI error: {:?}",
            app.messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>()
        );
        let _ = ui_before;
    }
}

/// Coverage rule (bd-cv653.9.2 renderer registry): every native agent-facing
/// tool has an explicit renderer entry. Only extension-defined tools use the
/// generic/custom-renderer fallback. These tests also pin representative
/// argument shaping and hostile-input clipping.
#[cfg(test)]
mod tool_invocation_summary_coverage {
    use super::{tool_invocation_renderer, tool_invocation_summary};

    #[test]
    fn every_native_tool_has_a_registered_card_renderer() {
        let native_tools = [
            "read",
            "bash",
            "edit",
            "write",
            "grep",
            "find",
            "ls",
            "hashline_edit",
            "jobs",
            "hub",
            "security_scan",
            "web_search",
            "eval",
            "github",
            "ast_grep",
            "ast_edit",
            "lsp",
            "debug",
            "inspect_image",
            "read_media",
            "generate_image",
            "tts",
            "computer",
            "browser",
            "subagent",
            "retain",
            "recall",
            "reflect",
            "memory_edit",
            "learn",
            "manage_skill",
            "ask",
            "todo",
            "submit_plan",
            "xdev",
        ];
        for name in native_tools {
            assert!(
                tool_invocation_renderer(name).is_some(),
                "{name} must not use the generic card fallback"
            );
        }
        assert!(
            tool_invocation_renderer("mcp__docs__search").is_some(),
            "the dynamic MCP namespace needs a renderer"
        );
        assert!(
            tool_invocation_renderer("extension_owned_tool").is_none(),
            "extension tools retain their custom/generic renderer bridge"
        );
        assert!(
            tool_invocation_renderer("mcp__").is_none(),
            "the MCP namespace prefix alone is not a mounted tool"
        );
    }

    #[test]
    fn path_tools_summarize_the_target() {
        let args = serde_json::json!({ "path": "src/main.rs" });
        for name in ["read", "write", "edit", "hashline_edit", "ls"] {
            let summary =
                tool_invocation_summary(name, &args).unwrap_or_else(|| panic!("{name} uncovered"));
            assert!(
                summary.contains("src/main.rs"),
                "{name}: head must cite the target path: {summary}"
            );
        }
    }

    #[test]
    fn ls_uses_the_documented_current_directory_default() {
        assert_eq!(
            tool_invocation_summary("ls", &serde_json::json!({})).as_deref(),
            Some(".")
        );
        assert_eq!(
            tool_invocation_summary("ls", &serde_json::json!({"path": null})).as_deref(),
            Some(".")
        );
        assert!(tool_invocation_summary("ls", &serde_json::json!({"path": 42})).is_none());
    }

    #[test]
    fn bash_elides_multiline_commands_to_the_safe_first_line() {
        let args = serde_json::json!({ "command": "cargo test\nrm -rf /tmp/second-line" });
        let summary = tool_invocation_summary("bash", &args).expect("bash covered");
        assert!(summary.starts_with("cargo test"), "head: {summary}");
        assert!(summary.ends_with('…'), "multiline must elide: {summary}");
        assert!(
            !summary.contains("second-line"),
            "elided lines must not leak"
        );
    }

    #[test]
    fn search_tools_cite_pattern_and_scope() {
        let scoped = tool_invocation_summary(
            "grep",
            &serde_json::json!({ "pattern": "TODO", "path": "src" }),
        )
        .expect("grep scoped");
        assert!(
            scoped.contains("TODO") && scoped.contains("in src"),
            "{scoped}"
        );
        let bare = tool_invocation_summary("grep", &serde_json::json!({ "pattern": "TODO" }))
            .expect("grep bare");
        assert_eq!(bare, "TODO");
    }

    #[test]
    fn hostile_command_has_control_characters_dropped() {
        let args = serde_json::json!({ "command": "echo \u{1b}[31mred\u{1b}[0m" });
        let summary = tool_invocation_summary("bash", &args).expect("bash covered");
        assert!(
            !summary.contains('\x1b'),
            "ESC must be stripped: {summary:?}"
        );
    }

    #[test]
    fn newer_tool_families_render_meaningful_heads() {
        assert_eq!(
            tool_invocation_summary(
                "ask",
                &serde_json::json!({"questions": [{"question": "Which target?"}]})
            )
            .as_deref(),
            Some("Which target?")
        );
        assert_eq!(
            tool_invocation_summary(
                "lsp",
                &serde_json::json!({"action": " definition ", "file": " src/main.rs "})
            )
            .as_deref(),
            Some("definition · src/main.rs")
        );
        assert_eq!(
            tool_invocation_summary(
                "subagent",
                &serde_json::json!({"agent": " reviewer ", "task": " audit the patch "})
            )
            .as_deref(),
            Some("reviewer: audit the patch")
        );
        assert_eq!(
            tool_invocation_summary("mcp__docs__search", &serde_json::json!({})).as_deref(),
            Some("MCP docs · search")
        );
    }

    #[test]
    fn registered_renderers_reject_incomplete_arguments() {
        for name in ["ask", "todo", "web_search", "submit_plan", "xdev"] {
            assert!(tool_invocation_summary(name, &serde_json::json!({})).is_none());
        }
        assert!(
            tool_invocation_summary(
                "lsp",
                &serde_json::json!({"action": "   ", "file": "src/main.rs"})
            )
            .is_none()
        );
        assert!(
            tool_invocation_summary(
                "subagent",
                &serde_json::json!({"agent": "reviewer", "task": "   "})
            )
            .is_none()
        );
        assert!(
            tool_invocation_summary("subagent", &serde_json::json!({"task": "audit"})).is_none()
        );
        assert!(
            tool_invocation_summary("subagent", &serde_json::json!({"agent": "reviewer"}))
                .is_none()
        );
        assert!(tool_invocation_summary("subagent", &serde_json::json!({"tasks": []})).is_none());
        assert!(
            tool_invocation_summary(
                "subagent",
                &serde_json::json!({
                    "agent": "reviewer",
                    "task": "audit",
                    "tasks": [{"agent": "reviewer", "task": "parallel audit"}]
                })
            )
            .is_none()
        );
    }
}
