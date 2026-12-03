//! Interactive TUI mode using charmed_rust (bubbletea/lipgloss/bubbles/glamour).
//!
//! This module provides the full interactive terminal interface for Pi,
//! implementing the Elm Architecture for state management.
//!
//! ## Features
//!
//! - **Multi-line editor**: Full text area with line wrapping and history
//! - **Viewport scrolling**: Scrollable conversation history with keyboard navigation
//! - **Slash commands**: Built-in commands like /help, /clear, /model, /exit
//! - **Token tracking**: Real-time cost and token usage display
//! - **Markdown rendering**: Assistant responses rendered with syntax highlighting

use asupersync::Cx;
use asupersync::channel::mpsc;
use asupersync::runtime::RuntimeHandle;
use asupersync::sync::{Mutex, OwnedMutexGuard};
use async_trait::async_trait;
use bubbles::cursor::{BlinkCanceledMsg, BlinkMsg as CursorBlinkMsg, InitialBlinkMsg};
use bubbles::spinner::{SpinnerModel, TickMsg as SpinnerTickMsg, spinners};
use bubbles::textarea::TextArea;
use bubbles::viewport::Viewport;
use bubbletea::{
    Cmd, KeyMsg, KeyType, Message, Model as BubbleteaModel, MouseButton, MouseMsg, Program,
    WindowSizeMsg, batch, quit, sequence,
};
use chrono::Utc;
use crossterm::{cursor, terminal};
use futures::future::BoxFuture;
use glamour::StyleConfig as GlamourStyleConfig;
use glob::Pattern;
use serde_json::{Value, json};

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::agent::{
    AbortHandle, Agent, AgentEvent, AgentSession, QueueMode, QueuedAgentMessage,
    SessionActionAdmissionGate,
};
use crate::autocomplete::{AutocompleteCatalog, AutocompleteItem, AutocompleteItemKind};
use crate::config::{Config, ExtensionPolicyConfig, SettingsScope, parse_queue_mode_or_default};
use crate::extensions::{
    EXTENSION_EVENT_TIMEOUT_MS, ExtensionDeliverAs, ExtensionEventName, ExtensionHostActions,
    ExtensionManager, ExtensionSendMessage, ExtensionSendUserMessage, ExtensionSession,
    ExtensionUiRequest, ExtensionUiResponse,
};
use crate::keybindings::{AppAction, KeyBinding, KeyBindings};
use crate::model::{
    AssistantMessageEvent, ContentBlock, CustomMessage, Message as ModelMessage, StopReason,
    TextContent, ThinkingLevel, Usage, UserContent, UserMessage,
};
use crate::models::{ModelEntry, ModelRegistry, default_models_path};
use crate::package_manager::PackageManager;
use crate::platform::VERSION;
use crate::providers;
use crate::resources::{DiagnosticKind, ResourceCliOptions, ResourceDiagnostic, ResourceLoader};
use crate::session::{Session, SessionEntry, SessionMessage, bash_execution_to_text};
use crate::theme::{Theme, TuiStyles};
use crate::tools::{process_file_arguments, resolve_read_path};
use crate::workspace::WorkspaceHandle;

#[cfg(all(feature = "clipboard", feature = "image-resize"))]
use arboard::Clipboard as ArboardClipboard;

mod agent;
#[cfg(feature = "ftui")]
pub(crate) use agent::tool_invocation_summary;
mod commands;
mod conversation;
mod ext_session;
mod file_refs;
mod keybindings;
/// Crate-visible because the ftui stack drives the same `/share` implementation
/// rather than growing a second copy of it (bd-ydz1t.1). Only `run_share` and
/// `ShareOutcome` are exported; everything else stays private to this stack.
pub(crate) mod login_flow;
mod model_selector_ui;
mod perf;
// Both terminal stacks share the SDK-backed review and model-role lifecycle.
#[path = "interactive_ftui/plan_commands.rs"]
pub(crate) mod plan_commands;
pub(crate) mod program_status;
pub(crate) mod share;
mod state;
mod text_utils;
mod tool_render;
mod tree;
mod tree_ui;
mod view;
pub(crate) mod workspace_reports;

use self::agent::build_user_message;
pub(crate) use self::agent::extension_commands_for_catalog;
/// Shared with the ftui stack so `/copy` behaves and reports identically on
/// both; see the function's own note.
pub(crate) use self::commands::copy_text_to_clipboard;
pub(crate) use self::commands::resolve_model_selector;
#[cfg(feature = "ftui")]
pub(crate) use self::commands::windows_clipboard_images_use_powershell;
pub use self::commands::{
    SlashCommand, model_entry_matches, parse_scoped_model_patterns, resolve_scoped_model_entries,
    strip_thinking_level_suffix,
};
use self::commands::{
    format_startup_oauth_hint, parse_bash_command, parse_extension_command,
    should_show_startup_oauth_hint,
};
// Session→conversation snapshot; re-exported for the ftui migration stack
// (bd-cv653.9.1) to rebuild its transcript after /resume.
pub use self::conversation::conversation_from_session;
use self::program_status::{ProgramResume, ProgramStatus, TerminalStatus};
pub(crate) use self::tree::{
    branch_candidates, fork_candidates, format_branch_candidates, format_fork_candidates,
    select_branch_candidate, select_fork_candidate,
};

/// Authorize terminal restoration for the actual Pi CLI launch.
///
/// Call once with the original Pi argument vector, before opening an
/// interactive interface. Library-only hosts remain opted out because their
/// executable and caller-supplied session policy may not follow Pi's CLI.
pub fn configure_terminal_resume_for_cli(raw_args: &[String]) {
    program_status::configure_cli_resume(raw_args);
}

/// Where `/export` writes when it is given no argument.
///
/// Free rather than a `PiApp` method because the ftui stack runs the same
/// `/export` (bd-cv653) and must not name its files differently: an exported
/// conversation should land in the same place whichever stack wrote it.
pub(crate) fn default_export_path(cwd: &Path, session: &Session) -> PathBuf {
    if let Some(path) = session.path.as_ref() {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session");
        return cwd.join(format!("pi-session-{stem}.html"));
    }
    let id = crate::session_picker::truncate_session_id(&session.header.id, 8);
    cwd.join(format!("pi-session-unsaved-{id}.html"))
}

/// Resolve an explicit `/export <path>` argument against the working
/// directory. A relative path is joined; an absolute one is taken as given.
pub(crate) fn resolve_output_path(cwd: &Path, raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw.is_empty() {
        return cwd.join("pi-session.html");
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}
#[cfg(feature = "ftui")]
pub(crate) use self::ext_session::render_extension_ui_prompt;
use self::ext_session::{InteractiveExtensionHostActions, InteractiveExtensionSession};
pub use self::ext_session::{format_extension_ui_prompt, parse_extension_ui_response};
pub(crate) use self::file_refs::{extract_file_references, names_an_empty_file};
use self::file_refs::{
    file_url_to_path, format_file_ref, path_for_display, strip_wrapping_quotes,
    unescape_dragged_path,
};
use self::perf::{
    CRITICAL_KEEP_MESSAGES, FrameTimingStats, MemoryLevel, MemoryMonitor, MessageRenderCache,
    RenderBuffers, TuiPressureController, micros_as_u64,
};
pub use self::state::{AgentState, InputMode, PendingInput};
// Shared with the ftui stack (issue #208): one dropdown state machine, one
// command catalog, so slash-command completion cannot drift between surfaces.
pub(crate) use self::state::AutocompleteState;
use self::state::{
    BranchPickerOverlay, CapabilityAction, CapabilityPromptOverlay, ExtensionCustomOverlay,
    ForkDraft, GoalCancellation, GoalInvocation, HistoryList, InjectedMessageQueue,
    InteractiveMessageQueue, LoginAttempt, LoginAttemptControl, PendingLoginKind, PendingOAuth,
    QueuedMessageKind, ReturnedForkInput, SessionPickerOverlay, SettingsUiEntry, SettingsUiState,
    TOOL_COLLAPSE_PREVIEW_LINES, ThemePickerItem, ThemePickerOverlay, ToolProgress, format_count,
};
pub use self::state::{ConversationMessage, MessageRole};
use self::text_utils::{queued_message_preview, truncate};
use self::tool_render::{format_tool_output, render_tool_message};
use self::tree::{
    PendingTreeNavigation, TreeCustomPromptState, TreeSelectorState, TreeSummaryChoice,
    TreeSummaryPromptState, TreeUiState, collect_tree_branch_entries,
    resolve_tree_selector_initial_id, view_tree_ui,
};

// ============================================================================
// Tmux wheel scroll guard
// ============================================================================

/// RAII guard that overrides tmux WheelUp/WheelDown bindings for the current
/// pane so that mouse wheel events are forwarded to the application instead of
/// triggering tmux copy-mode.  When dropped (including on panic), the original
/// bindings are restored.
///
/// The override is pane-scoped: other panes in the same tmux session are not
/// affected.  If `PI_TMUX_WHEEL_OVERRIDE=0` is set, no override is installed.
struct TmuxWheelGuard {
    /// Original WheelUp binding (None if there was no binding).
    saved_wheel_up: Option<String>,
    /// Original WheelDown binding (None if there was no binding).
    saved_wheel_down: Option<String>,
}

impl TmuxWheelGuard {
    /// Attempt to install pane-scoped tmux wheel overrides.
    ///
    /// Returns `None` if:
    /// - Not running inside tmux (`$TMUX` unset)
    /// - `PI_TMUX_WHEEL_OVERRIDE=0` env is set
    /// - `tmux` binary is not available or returns errors
    fn install() -> Option<Self> {
        // Respect opt-out env var.
        if std::env::var("PI_TMUX_WHEEL_OVERRIDE").is_ok_and(|v| v == "0") {
            return None;
        }

        // Check if we're in tmux.
        std::env::var_os("TMUX")?;

        // Get the current pane ID.
        let pane = std::process::Command::new("tmux")
            .env_remove("OSC7577_TOKEN")
            .args(["display-message", "-p", "#{pane_id}"])
            .output()
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    String::from_utf8(o.stdout)
                        .ok()
                        .map(|s| s.trim().to_string())
                } else {
                    None
                }
            })?;

        if pane.is_empty() {
            return None;
        }

        // Save existing WheelUpPane/WheelDownPane bindings so we can restore them.
        let saved_wheel_up = Self::get_binding("WheelUpPane");
        let saved_wheel_down = Self::get_binding("WheelDownPane");

        // `bind-key -T root` is global, so make the binding conditional on the
        // current pane and delegate to the original command for all other panes.
        Self::install_binding_for_pane(&pane, "WheelUpPane", saved_wheel_up.as_deref());
        Self::install_binding_for_pane(&pane, "WheelDownPane", saved_wheel_down.as_deref());

        Some(Self {
            saved_wheel_up,
            saved_wheel_down,
        })
    }

    /// Query the current tmux binding for a key in the root table.
    fn get_binding(key: &str) -> Option<String> {
        let output = std::process::Command::new("tmux")
            .env_remove("OSC7577_TOKEN")
            .args(["list-keys", "-T", "root"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Each line looks like: bind-key    -T root    WheelUpPane    if-shell -F ...
        for line in stdout.lines() {
            if Self::binding_key_and_command(line).is_some_and(|(bound_key, _)| bound_key == key) {
                return Some(line.trim().to_string());
            }
        }
        None
    }

    /// Extract the bound command payload from a `list-keys` line.
    fn binding_command(saved_line: &str, key_name: &str) -> Option<String> {
        let (bound_key, command) = Self::binding_key_and_command(saved_line)?;
        (bound_key == key_name && !command.is_empty()).then(|| command.to_string())
    }

    fn binding_key_and_command(saved_line: &str) -> Option<(&str, &str)> {
        let (_, bind_end) = Self::next_shell_token_bounds(saved_line, 0)?;
        if saved_line.get(..bind_end)? != "bind-key" {
            return None;
        }

        let mut cursor = bind_end;
        loop {
            let (token_start, token_end) = Self::next_shell_token_bounds(saved_line, cursor)?;
            let token = saved_line.get(token_start..token_end)?;
            cursor = token_end;

            match token {
                "-T" | "-N" => {
                    let (_, value_end) = Self::next_shell_token_bounds(saved_line, cursor)?;
                    cursor = value_end;
                }
                _ if token.starts_with('-') => {}
                _ => {
                    let command = saved_line.get(cursor..)?.trim_start();
                    return Some((token, command));
                }
            }
        }
    }

    const fn next_shell_token_bounds(input: &str, from: usize) -> Option<(usize, usize)> {
        let bytes = input.as_bytes();
        let mut idx = from;
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            return None;
        }

        let start = idx;
        let mut in_single = false;
        let mut in_double = false;
        while idx < bytes.len() {
            let byte = bytes[idx];
            if in_single {
                if byte == b'\'' {
                    in_single = false;
                }
                idx += 1;
                continue;
            }
            if in_double {
                if byte == b'\\' && idx + 1 < bytes.len() {
                    idx += 2;
                    continue;
                }
                if byte == b'"' {
                    in_double = false;
                }
                idx += 1;
                continue;
            }

            match byte {
                b'\'' => {
                    in_single = true;
                    idx += 1;
                }
                b'"' => {
                    in_double = true;
                    idx += 1;
                }
                b'\\' if idx + 1 < bytes.len() => {
                    idx += 2;
                }
                _ if byte.is_ascii_whitespace() => break,
                _ => {
                    idx += 1;
                }
            }
        }

        Some((start, idx))
    }

    /// Install a tmux mouse-wheel override that only applies to `pane`.
    fn install_binding_for_pane(pane: &str, key_name: &str, saved_line: Option<&str>) {
        let fallback = saved_line
            .and_then(|line| Self::binding_command(line, key_name))
            .unwrap_or_default();
        let args = Self::pane_scoped_binding_args(pane, key_name, fallback);
        let _ = std::process::Command::new("tmux")
            .env_remove("OSC7577_TOKEN")
            .args(&args)
            .status();
    }

    fn pane_scoped_binding_args(pane: &str, key_name: &str, fallback: String) -> Vec<String> {
        let condition = format!("#{{==:#{{pane_id}},{pane}}}");
        vec![
            "bind-key".to_string(),
            "-T".to_string(),
            "root".to_string(),
            key_name.to_string(),
            "if-shell".to_string(),
            "-F".to_string(),
            condition,
            "send-keys -M".to_string(),
            fallback,
        ]
    }

    /// Restore the original binding for a wheel direction, or unbind if there
    /// was no previous binding.
    fn restore_binding(saved: Option<&str>, key_name: &str) {
        if let Some(line) = saved {
            // Restore the exact serialized bind-key command that tmux gave us.
            Self::run_tmux_command_line(line);
        } else {
            // No previous binding — unbind to revert to tmux default behavior.
            let _ = std::process::Command::new("tmux")
                .env_remove("OSC7577_TOKEN")
                .args(["unbind-key", "-T", "root", key_name])
                .stdin(std::process::Stdio::null())
                .status();
        }
    }

    fn run_tmux_command_line(command: &str) {
        use std::io::Write as _;

        let mut cmd = std::process::Command::new("tmux");
        cmd.env_remove("OSC7577_TOKEN")
            .args(["source-file", "-"])
            .stdin(std::process::Stdio::piped());
        let Ok(mut child) = crate::tools::guard_process_spawn(|| cmd.spawn()) else {
            return;
        };

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(command.as_bytes());
            let _ = stdin.write_all(b"\n");
        }

        let _ = child.wait();
    }
}

impl Drop for TmuxWheelGuard {
    fn drop(&mut self) {
        Self::restore_binding(self.saved_wheel_up.as_deref(), "WheelUpPane");
        Self::restore_binding(self.saved_wheel_down.as_deref(), "WheelDownPane");
    }
}

// ============================================================================
// Helpers
// ============================================================================

/// Compute the maximum visible items for overlay pickers (model selector,
/// session picker, settings, branch picker, etc.) based on the terminal height.
///
/// The overlay typically needs ~8 rows of chrome: title, search field, divider,
/// pagination hint, detail line, help footer, and margins.  We reserve that
/// overhead and clamp the result to `[3, 30]` so the UI stays usable on very
/// small terminals while allowing taller lists on large ones.
fn overlay_max_visible(term_height: usize) -> usize {
    const OVERLAY_CHROME_ROWS: usize = 8;
    term_height.saturating_sub(OVERLAY_CHROME_ROWS).clamp(3, 30)
}

// ============================================================================
// Slash Commands
// ============================================================================

impl PiApp {
    /// Rebuild viewport content after conversation state changes.
    /// If `follow_tail` is true the viewport is scrolled to the very bottom;
    /// otherwise the current scroll position is preserved.
    fn refresh_conversation_viewport(&mut self, follow_tail: bool) {
        let vp_start = if self.frame_timing.enabled {
            Some(std::time::Instant::now())
        } else {
            None
        };

        // When the user has scrolled away (follow_tail == false), preserve
        // the absolute y_offset so new content appended at the bottom does
        // not shift the lines the user is reading.
        let saved_offset = if follow_tail {
            None
        } else {
            Some(self.conversation_viewport.y_offset())
        };

        let content = self.build_conversation_content();
        let trimmed = content.trim_end();
        let effective = self.view_effective_conversation_height().max(1);
        self.conversation_viewport.height = effective;
        self.conversation_viewport.set_content(trimmed);

        if follow_tail {
            self.conversation_viewport.goto_bottom();
            self.follow_stream_tail = true;
        } else if let Some(offset) = saved_offset {
            // Restore the exact scroll position. set_y_offset() clamps to
            // max_y_offset internally, so this is safe even if content shrank.
            self.conversation_viewport.set_y_offset(offset);
        }

        if let Some(start) = vp_start {
            self.frame_timing
                .record_viewport_sync(micros_as_u64(start.elapsed().as_micros()));
        }
    }

    /// Scroll the conversation viewport to the bottom.
    fn scroll_to_bottom(&mut self) {
        self.refresh_conversation_viewport(true);
    }

    fn scroll_to_last_match(&mut self, needle: &str) {
        let content = self.build_conversation_content();
        let trimmed = content.trim_end();
        let effective = self.view_effective_conversation_height().max(1);
        self.conversation_viewport.height = effective;
        self.conversation_viewport.set_content(trimmed);

        let mut last_index = None;
        for (idx, line) in trimmed.lines().enumerate() {
            if line.contains(needle) {
                last_index = Some(idx);
            }
        }

        if let Some(idx) = last_index {
            self.conversation_viewport.set_y_offset(idx);
            self.follow_stream_tail = false;
        } else {
            self.conversation_viewport.goto_bottom();
            self.follow_stream_tail = true;
        }
    }

    /// Handle a mouse wheel event, routing it to the appropriate overlay or
    /// the conversation viewport.  Returns `None` (no command needed).
    fn handle_mouse_wheel(&mut self, is_up: bool) -> Option<Cmd> {
        // Priority 1: tree UI captures everything.
        if self.tree_ui.is_some() {
            // Tree UI has its own scroll; we don't intercept here.
            return None;
        }

        // Priority 2: model selector overlay.
        if let Some(ref mut selector) = self.model_selector {
            if is_up {
                selector.select_prev();
            } else {
                selector.select_next();
            }
            return None;
        }

        // Priority 3: session picker overlay.
        if let Some(ref mut picker) = self.session_picker {
            if is_up {
                picker.select_prev();
            } else {
                picker.select_next();
            }
            return None;
        }

        // Priority 4: settings UI overlay.
        if let Some(ref mut settings) = self.settings_ui {
            if is_up {
                settings.select_prev();
            } else {
                settings.select_next();
            }
            return None;
        }

        // Priority 5: theme picker overlay.
        if let Some(ref mut picker) = self.theme_picker {
            if is_up {
                picker.select_prev();
            } else {
                picker.select_next();
            }
            return None;
        }

        // Priority 6: branch picker overlay.
        if let Some(ref mut picker) = self.branch_picker {
            if is_up {
                picker.select_prev();
            } else {
                picker.select_next();
            }
            return None;
        }

        // No overlay open: scroll the conversation viewport.
        // Sync content before scrolling (same pattern as PageUp/PageDown).
        let saved_offset = self.conversation_viewport.y_offset();
        let content = self.build_conversation_content();
        let effective = self.view_effective_conversation_height().max(1);
        self.conversation_viewport.height = effective;
        self.conversation_viewport.set_content(content.trim_end());
        self.conversation_viewport.set_y_offset(saved_offset);

        if is_up {
            self.conversation_viewport.scroll_up(1);
            self.follow_stream_tail = false;
        } else {
            self.conversation_viewport.scroll_down(1);
            // Re-enable auto-follow if scrolled back to the bottom. The
            // viewport content/height were synced just above, so its own
            // at_bottom() is authoritative — rebuilding the whole
            // conversation again here doubled the cost of every wheel tick
            // (bd-k4l7w).
            if self.conversation_viewport.at_bottom() {
                self.follow_stream_tail = true;
            }
        }
        None
    }

    fn apply_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.styles = self.theme.tui_styles();
        self.markdown_style = self.theme.glamour_style_config();
        self.markdown_style.code_block.block.margin =
            Some(self.config.markdown_code_block_indent() as usize);
        self.spinner =
            SpinnerModel::with_spinner(spinners::dot()).style(self.styles.accent.clone());

        self.message_render_cache.invalidate_all();
        let content = self.build_conversation_content();
        let effective = self.view_effective_conversation_height().max(1);
        self.conversation_viewport.height = effective;
        self.conversation_viewport.set_content(content.trim_end());
    }

    fn persist_project_theme(&self, theme_name: &str) -> crate::error::Result<()> {
        let settings_path = self.cwd.join(Config::project_dir()).join("settings.json");
        let mut settings = if settings_path.exists() {
            let content = std::fs::read_to_string(&settings_path)?;
            serde_json::from_str::<Value>(&content)?
        } else {
            json!({})
        };

        let obj = settings.as_object_mut().ok_or_else(|| {
            crate::error::Error::config(format!(
                "Settings file is not a JSON object: {}",
                settings_path.display()
            ))
        })?;
        obj.insert("theme".to_string(), Value::String(theme_name.to_string()));

        if let Some(parent) = settings_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(settings_path, serde_json::to_string_pretty(&settings)?)?;
        Ok(())
    }

    fn apply_queue_modes(&self, steering_mode: QueueMode, follow_up_mode: QueueMode) {
        if let Ok(mut queue) = self.message_queue.lock() {
            queue.set_modes(steering_mode, follow_up_mode);
        }
        if let Ok(mut queue) = self.injected_queue.lock() {
            queue.set_modes(steering_mode, follow_up_mode);
        }

        if let Ok(mut agent_guard) = self.agent.try_lock() {
            agent_guard.set_queue_modes(steering_mode, follow_up_mode);
            return;
        }

        let agent = Arc::clone(&self.agent);
        let runtime_handle = self.runtime_handle.clone();
        let task_cx = Cx::current().unwrap_or_else(Cx::for_request);
        runtime_handle.spawn(async move {
            if let Ok(mut agent_guard) = agent.lock(&task_cx).await {
                agent_guard.set_queue_modes(steering_mode, follow_up_mode);
            }
        });
    }

    fn session_transition_blocker(&self) -> Option<&'static str> {
        if self.plan_request.is_some() {
            return Some("Plan control is still settling; try again when it finishes");
        }
        if self.model_selection.is_some() {
            return Some("Model selection is still saving; try again when it finishes");
        }
        if self.agent_state != AgentState::Idle {
            return Some("Cannot change sessions while processing");
        }
        if !self.pending_inputs.is_empty() {
            return Some(
                "Queued input is still pending; finish or restore it before changing sessions",
            );
        }

        let Ok(agent) = self.agent.try_lock() else {
            return Some("Session busy; try again");
        };
        if agent.queued_message_count() > 0 {
            return Some(
                "Queued input is still pending; finish or restore it before changing sessions",
            );
        }
        drop(agent);

        let Ok(user_queue) = self.message_queue.try_lock() else {
            return Some("Session queue busy; try again");
        };
        if user_queue.pending_count() > 0 {
            return Some(
                "Queued input is still pending; finish or restore it before changing sessions",
            );
        }
        drop(user_queue);

        let Ok(injected_queue) = self.injected_queue.try_lock() else {
            return Some("Session queue busy; try again");
        };
        (injected_queue.pending_count() > 0).then_some(
            "Queued input is still pending; finish or restore it before changing sessions",
        )
    }

    async fn try_install_session(
        session: &Arc<Mutex<Session>>,
        agent: &Arc<Mutex<InteractiveAgent>>,
        admission: &SessionActionAdmissionGate,
        mut new_session: Session,
        messages_for_agent: Vec<ModelMessage>,
        thinking_level: Option<ThinkingLevel>,
        preserve_cost: bool,
    ) -> std::result::Result<Option<String>, &'static str> {
        let cx = crate::agent_cx::AgentCx::for_current_or_request();
        let permit = admission
            .acquire(cx.cx())
            .await
            .map_err(|_| "Session busy; session change was not applied")?;
        // Owned guards are Send: this future is spawned and holds both locks across the saves.
        let Ok(mut agent_guard) = OwnedMutexGuard::try_lock(Arc::clone(agent)) else {
            return Err("Agent busy; session change was not applied");
        };
        let Ok(mut session_guard) = OwnedMutexGuard::try_lock(Arc::clone(session)) else {
            return Err("Session busy; session change was not applied");
        };
        let target_plan_mode = if agent_guard.shared_tools().snapshot().builtins_disabled() {
            crate::plan::PlanMode::Off
        } else {
            crate::plan::startup_plan_mode(&new_session)
                .map_err(|_| "Invalid saved plan checkpoint; session change was not applied")?
        };
        let replacement_prompt =
            crate::plan::replacement_system_prompt(&agent_guard, session, &session_guard)
                .map_err(|_| "Plan context cleanup failed; session change was not applied")?;

        let departing_services = (session_guard.header.id != new_session.header.id)
            .then(|| agent_guard.service_owner(session_guard.header.id.clone()));
        let retiring_session = !crate::cost::same_session_target(&session_guard, &new_session);
        let save_enabled = agent_guard.handle.session().save_enabled();
        let preserve_cost = preserve_cost || session_guard.header.id == new_session.header.id;
        let mut retiring_budget = agent_guard.cost_budget().cloned();
        if let Some(budget) = &retiring_budget {
            if save_enabled {
                let source_admission = agent_guard.handle.session().provider_admission_gate();
                crate::agent::flush_turn_autosave(
                    &mut session_guard,
                    &source_admission,
                    crate::session::AutosaveFlushTrigger::Manual,
                    Some((budget, cx.cx())),
                )
                .await
                .map_err(|error| {
                    source_admission.block(error.to_string());
                    "Failed to save model spend; session change was not applied"
                })?;
                if retiring_session {
                    let prepared = budget.prepare_handoff(&session_guard).map_err(
                        |_| "Failed to prepare model cost ancestry; session change was not applied",
                    )?;
                    prepared.checkpoint(&mut session_guard).map_err(
                        |_| "Failed to retain model cost ancestry; session change was not applied",
                    )?;
                    session_guard.save().await.map_err(
                        |_| "Failed to save model cost ancestry; session change was not applied",
                    )?;
                    retiring_budget = Some(prepared);
                }
            } else {
                budget
                    .checkpoint(&mut session_guard)
                    .map_err(|_| "Failed to read model spend; session change was not applied")?;
            }
        }
        let mut cost_budget = retiring_budget
            .as_ref()
            .map(|budget| budget.for_replacement(&new_session, preserve_cost))
            .transpose()
            .map_err(|_| "Invalid model spend; session change was not applied")?;
        if save_enabled
            && let Some(budget) = &cost_budget
            && retiring_budget
                .as_ref()
                .is_none_or(|source| !source.same_tree(budget))
        {
            // Session-switch hooks and /btw may run before the next main turn.
            // Register the fresh account while this candidate is still private;
            // its failure must leave the previous live view and account intact.
            let candidate_admission = crate::agent::ProviderAdmissionGate::default();
            crate::agent::flush_turn_autosave(
                &mut new_session,
                &candidate_admission,
                crate::session::AutosaveFlushTrigger::Manual,
                Some((budget, cx.cx())),
            )
            .await
            .map_err(|_| "Failed to initialize model spend; session change was not applied")?;
        }
        if preserve_cost
            && let (Some(candidate_budget), Some(source_budget)) = (&cost_budget, &retiring_budget)
        {
            candidate_budget
                .checkpoint(&mut new_session)
                .map_err(|_| "Failed to retain model spend; session change was not applied")?;
            if save_enabled {
                new_session.save().await.map_err(
                    |_| "Failed to save retained model spend; session change was not applied",
                )?;
            }
            let retained = source_budget.for_replacement(&new_session, true).map_err(
                |_| "Failed to retain active model cost source; session change was not applied",
            )?;
            retained.checkpoint(&mut new_session).map_err(
                |_| "Failed to reconcile retained model spend; session change was not applied",
            )?;
            if save_enabled {
                new_session.save().await.map_err(
                    |_| "Failed to save reconciled model spend; session change was not applied",
                )?;
            }
            cost_budget = Some(retained);
        }
        // The source stays live if any candidate preparation fails. Once
        // retirement succeeds, install the replacement without another await.
        if save_enabled
            && retiring_session
            && let Some(budget) = &retiring_budget
        {
            budget.retire_session(&session_guard, cx.cx()).map_err(
                |_| "Failed to preserve background model spend; session change was not applied",
            )?;
        }
        *session_guard = new_session;
        agent_guard.set_cost_budget(cost_budget);
        agent_guard.replace_messages(messages_for_agent);
        if let Some(level) = thinking_level {
            agent_guard.stream_options_mut().thinking_level = Some(level);
        }
        agent_guard.session_was_replaced(target_plan_mode);
        agent_guard.set_system_prompt(replacement_prompt);
        crate::plan::bind_recovered_plan_submission(
            agent_guard.handle.session_mut(),
            &session_guard,
        );
        admission.advance_generation();
        // Commit both views before fencing the departing service owner. A
        // failed candidate must retain its live services; cleanup after this
        // point cannot turn the installed replacement into a reported failure.
        let shutdown = departing_services
            .as_ref()
            .map(crate::hub::begin_session_shutdown);
        drop(session_guard);
        drop(agent_guard);
        drop(permit);
        Ok(match shutdown {
            Some(shutdown) => Self::finish_departing_services(shutdown).await,
            None => None,
        })
    }

    async fn finish_departing_services(
        shutdown: crate::error::Result<crate::hub::ServiceShutdown>,
    ) -> Option<String> {
        let result = match shutdown {
            Ok(shutdown) => shutdown.finish().await,
            Err(error) => Err(error),
        };
        result.err().map(|error| {
            tracing::warn!(%error, "previous session service cleanup incomplete after replacement");
            format!(
                "Session changed, but services from the previous session could not be fully stopped: {error}"
            )
        })
    }

    fn toggle_queue_mode_setting(&mut self, entry: SettingsUiEntry) {
        let (key, current) = match entry {
            SettingsUiEntry::SteeringMode => ("steeringMode", self.config.steering_queue_mode()),
            SettingsUiEntry::FollowUpMode => ("followUpMode", self.config.follow_up_queue_mode()),
            _ => return,
        };

        let next = match current {
            QueueMode::All => QueueMode::OneAtATime,
            QueueMode::OneAtATime => QueueMode::All,
        };

        let patch = match entry {
            SettingsUiEntry::SteeringMode => json!({ "steeringMode": next.as_str() }),
            SettingsUiEntry::FollowUpMode => json!({ "followUpMode": next.as_str() }),
            _ => json!({}),
        };

        let global_dir = Config::global_dir();
        if let Err(err) =
            Config::patch_settings_with_roots(SettingsScope::Project, &global_dir, &self.cwd, patch)
        {
            self.status_message = Some(format!("Failed to update {key}: {err}"));
            return;
        }

        match entry {
            SettingsUiEntry::SteeringMode => {
                self.config.steering_mode = Some(next.as_str().to_string());
            }
            SettingsUiEntry::FollowUpMode => {
                self.config.follow_up_mode = Some(next.as_str().to_string());
            }
            _ => {}
        }

        let steering_mode = self.config.steering_queue_mode();
        let follow_up_mode = self.config.follow_up_queue_mode();
        self.apply_queue_modes(steering_mode, follow_up_mode);
        self.status_message = Some(format!("Updated {key}: {}", next.as_str()));
    }

    fn persist_project_settings_patch(&mut self, key: &str, patch: Value) -> bool {
        let global_dir = Config::global_dir();
        if let Err(err) =
            Config::patch_settings_with_roots(SettingsScope::Project, &global_dir, &self.cwd, patch)
        {
            self.status_message = Some(format!("Failed to update {key}: {err}"));
            return false;
        }
        true
    }

    fn effective_show_hardware_cursor(&self) -> bool {
        self.config
            .show_hardware_cursor
            .unwrap_or_else(|| std::env::var("PI_HARDWARE_CURSOR").is_ok_and(|val| val == "1"))
    }

    fn effective_default_permissive(&self) -> bool {
        self.config
            .extension_policy
            .as_ref()
            .and_then(|policy| policy.default_permissive)
            .unwrap_or(true)
    }

    fn has_loaded_extensions(&self) -> bool {
        self.extensions
            .as_ref()
            .is_some_and(ExtensionManager::has_loaded_extensions)
    }

    fn default_permissive_changes_require_extension_restart(&self) -> bool {
        self.has_loaded_extensions()
    }

    fn default_permissive_update_status(&self, next: bool) -> String {
        let mut status = format!(
            "Updated extensionPolicy.defaultPermissive: {}",
            bool_label(next)
        );
        if self.default_permissive_changes_require_extension_restart() {
            status.push_str(" (restart active extensions/session to apply)");
        }
        status
    }

    fn apply_hardware_cursor(show: bool) {
        let mut stdout = std::io::stdout();
        if show {
            let _ = crossterm::execute!(stdout, cursor::Show);
        } else {
            let _ = crossterm::execute!(stdout, cursor::Hide);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn toggle_settings_entry(&mut self, entry: SettingsUiEntry) {
        match entry {
            SettingsUiEntry::SteeringMode | SettingsUiEntry::FollowUpMode => {
                self.toggle_queue_mode_setting(entry);
            }
            SettingsUiEntry::EnableEval => {
                let next = !self
                    .config
                    .tools
                    .as_ref()
                    .and_then(|tools| tools.enable_eval)
                    .unwrap_or(false);
                if self.persist_project_settings_patch(
                    "tools.enableEval",
                    json!({ "tools": { "enable_eval": next, "enableEval": null } }),
                ) {
                    self.config.tools.get_or_insert_default().enable_eval = Some(next);
                    self.status_message = Some(format!(
                        "Updated tools.enableEval: {} (new session)",
                        bool_label(next)
                    ));
                }
            }
            SettingsUiEntry::EnableGithub => {
                let next = !self
                    .config
                    .tools
                    .as_ref()
                    .and_then(|tools| tools.enable_github)
                    .unwrap_or(false);
                if self.persist_project_settings_patch(
                    "tools.enableGithub",
                    json!({ "tools": { "enable_github": next, "enableGithub": null } }),
                ) {
                    self.config.tools.get_or_insert_default().enable_github = Some(next);
                    self.status_message = Some(format!(
                        "Updated tools.enableGithub: {} (new session)",
                        bool_label(next)
                    ));
                }
            }
            SettingsUiEntry::EnableSecurityScan => {
                let next = !self
                    .config
                    .tools
                    .as_ref()
                    .and_then(|tools| tools.enable_security_scan)
                    .unwrap_or(false);
                if self.persist_project_settings_patch(
                    "tools.enableSecurityScan",
                    json!({ "tools": { "enable_security_scan": next, "enableSecurityScan": null } }),
                ) {
                    self.config
                        .tools
                        .get_or_insert_default()
                        .enable_security_scan = Some(next);
                    self.status_message = Some(format!(
                        "Updated tools.enableSecurityScan: {} (new session)",
                        bool_label(next)
                    ));
                }
            }
            SettingsUiEntry::EnableSubagent => {
                let next = !self
                    .config
                    .tools
                    .as_ref()
                    .and_then(|tools| tools.enable_subagent)
                    .unwrap_or(false);
                if self.persist_project_settings_patch(
                    "tools.enableSubagent",
                    json!({ "tools": { "enable_subagent": next, "enableSubagent": null } }),
                ) {
                    self.config.tools.get_or_insert_default().enable_subagent = Some(next);
                    self.status_message = Some(format!(
                        "Updated tools.enableSubagent: {} (new session)",
                        bool_label(next)
                    ));
                }
            }
            SettingsUiEntry::DefaultPermissive => {
                let next = !self.effective_default_permissive();
                if self.persist_project_settings_patch(
                    "extensionPolicy.defaultPermissive",
                    json!({ "extensionPolicy": { "defaultPermissive": next } }),
                ) {
                    let policy = self
                        .config
                        .extension_policy
                        .get_or_insert_with(ExtensionPolicyConfig::default);
                    policy.default_permissive = Some(next);
                    self.status_message = Some(self.default_permissive_update_status(next));
                }
            }
            SettingsUiEntry::QuietStartup => {
                let next = !self.config.quiet_startup.unwrap_or(false);
                if self.persist_project_settings_patch(
                    "quietStartup",
                    json!({ "quiet_startup": next }),
                ) {
                    self.config.quiet_startup = Some(next);
                    self.status_message =
                        Some(format!("Updated quietStartup: {}", bool_label(next)));
                }
            }
            SettingsUiEntry::CollapseChangelog => {
                let next = !self.config.collapse_changelog.unwrap_or(false);
                if self.persist_project_settings_patch(
                    "collapseChangelog",
                    json!({ "collapse_changelog": next }),
                ) {
                    self.config.collapse_changelog = Some(next);
                    self.status_message =
                        Some(format!("Updated collapseChangelog: {}", bool_label(next)));
                }
            }
            SettingsUiEntry::HideThinkingBlock => {
                let next = !self.config.hide_thinking_block.unwrap_or(false);
                if self.persist_project_settings_patch(
                    "hideThinkingBlock",
                    json!({ "hide_thinking_block": next }),
                ) {
                    self.config.hide_thinking_block = Some(next);
                    self.thinking_visible = !next;
                    self.message_render_cache.invalidate_all();
                    self.scroll_to_bottom();
                    self.status_message =
                        Some(format!("Updated hideThinkingBlock: {}", bool_label(next)));
                }
            }
            SettingsUiEntry::ShowHardwareCursor => {
                let next = !self.effective_show_hardware_cursor();
                if self.persist_project_settings_patch(
                    "showHardwareCursor",
                    json!({ "show_hardware_cursor": next }),
                ) {
                    self.config.show_hardware_cursor = Some(next);
                    Self::apply_hardware_cursor(next);
                    self.status_message =
                        Some(format!("Updated showHardwareCursor: {}", bool_label(next)));
                }
            }
            SettingsUiEntry::DoubleEscapeAction => {
                let current = self
                    .config
                    .double_escape_action
                    .as_deref()
                    .unwrap_or("tree");
                let next = if current.eq_ignore_ascii_case("tree") {
                    "fork"
                } else if current.eq_ignore_ascii_case("fork") {
                    "none"
                } else {
                    "tree"
                };
                if self.persist_project_settings_patch(
                    "doubleEscapeAction",
                    json!({ "double_escape_action": next }),
                ) {
                    self.config.double_escape_action = Some(next.to_string());
                    self.last_escape_time = None;
                    self.status_message = Some(format!("Updated doubleEscapeAction: {next}"));
                }
            }
            SettingsUiEntry::EditorPaddingX => {
                let current = self.editor_padding_x.min(3);
                let next = match current {
                    0 => 1,
                    1 => 2,
                    2 => 3,
                    _ => 0,
                };
                if self.persist_project_settings_patch(
                    "editorPaddingX",
                    json!({ "editor_padding_x": next }),
                ) {
                    self.config.editor_padding_x = u32::try_from(next).ok();
                    self.editor_padding_x = next;
                    self.input
                        .set_width(self.term_width.saturating_sub(5 + self.editor_padding_x));
                    self.scroll_to_bottom();
                    self.status_message = Some(format!("Updated editorPaddingX: {next}"));
                }
            }
            SettingsUiEntry::AutocompleteMaxVisible => {
                let cycle = [3usize, 5, 8, 10, 12, 15, 20];
                let current = self.autocomplete.max_visible;
                let next = cycle
                    .iter()
                    .position(|value| *value == current)
                    .map_or(cycle[0], |idx| cycle[(idx + 1) % cycle.len()]);
                if self.persist_project_settings_patch(
                    "autocompleteMaxVisible",
                    json!({ "autocomplete_max_visible": next }),
                ) {
                    self.config.autocomplete_max_visible = u32::try_from(next).ok();
                    self.autocomplete.max_visible = next;
                    self.status_message = Some(format!("Updated autocompleteMaxVisible: {next}"));
                }
            }
            SettingsUiEntry::Theme => {
                self.settings_ui = None;
                let mut picker = ThemePickerOverlay::new(&self.cwd);
                picker.max_visible = overlay_max_visible(self.term_height);
                self.theme_picker = Some(picker);
            }
            SettingsUiEntry::Summary => {}
        }
    }

    // ========================================================================
    // Memory pressure actions (PERF-6)
    // ========================================================================

    /// Run memory pressure actions: progressive collapse (Pressure) and
    /// conversation truncation (Critical). Called from update_inner().
    fn run_memory_pressure_actions(&mut self) {
        let level = self.memory_monitor.level;

        // Progressive collapse: one tool output per second, oldest first.
        if self.memory_monitor.collapsing
            && self.memory_monitor.last_collapse.elapsed() >= std::time::Duration::from_secs(1)
        {
            if let Some(idx) = self.find_next_uncollapsed_tool_output() {
                self.messages[idx].collapsed = true;
                let placeholder = "[tool output collapsed due to memory pressure]".to_string();
                self.messages[idx].content = placeholder;
                self.messages[idx].thinking = None;
                self.memory_monitor.next_collapse_index = idx + 1;
                self.memory_monitor.last_collapse = std::time::Instant::now();
                self.memory_monitor.resample_now();
            } else {
                self.memory_monitor.collapsing = false;
            }
        }

        // Pressure level: remove thinking from messages older than last 10 turns.
        if level == MemoryLevel::Pressure || level == MemoryLevel::Critical {
            let msg_count = self.messages.len();
            if msg_count > 10 {
                for msg in &mut self.messages[..msg_count - 10] {
                    if msg.thinking.is_some() {
                        msg.thinking = None;
                    }
                }
            }
        }

        // Critical: truncate old messages (keep last CRITICAL_KEEP_MESSAGES).
        if level == MemoryLevel::Critical && !self.memory_monitor.truncated {
            let msg_count = self.messages.len();
            if msg_count > CRITICAL_KEEP_MESSAGES {
                let remove_count = msg_count - CRITICAL_KEEP_MESSAGES;
                self.messages.drain(..remove_count);
                self.messages.insert(
                    0,
                    ConversationMessage::new(
                        MessageRole::System,
                        "[conversation history truncated due to memory pressure — see session file for full history]".to_string(),
                        None,
                    ),
                );
                self.memory_monitor.next_collapse_index = 0;
                self.message_render_cache.clear();
            }
            self.memory_monitor.truncated = true;
            self.memory_monitor.resample_now();
        }
    }

    /// Find the next uncollapsed Tool message starting from `next_collapse_index`.
    fn find_next_uncollapsed_tool_output(&self) -> Option<usize> {
        let start = self.memory_monitor.next_collapse_index;
        (start..self.messages.len())
            .find(|&i| self.messages[i].role == MessageRole::Tool && !self.messages[i].collapsed)
    }

    fn format_settings_summary(&self) -> String {
        let theme_setting = self
            .config
            .theme
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string();
        let theme_setting = if theme_setting.is_empty() {
            "(default)".to_string()
        } else {
            theme_setting
        };

        let compaction_enabled = self.config.compaction_enabled();
        let reserve_tokens = self.config.compaction_reserve_tokens();
        let keep_recent = self.config.compaction_keep_recent_tokens();
        let steering = self.config.steering_queue_mode();
        let follow_up = self.config.follow_up_queue_mode();
        let tool_settings = self.config.tools.as_ref();
        let enable_eval = tool_settings
            .and_then(|tools| tools.enable_eval)
            .unwrap_or(false);
        let enable_github = tool_settings
            .and_then(|tools| tools.enable_github)
            .unwrap_or(false);
        let enable_security_scan = tool_settings
            .and_then(|tools| tools.enable_security_scan)
            .unwrap_or(false);
        let enable_subagent = tool_settings
            .and_then(|tools| tools.enable_subagent)
            .unwrap_or(false);
        let default_permissive = self.effective_default_permissive();
        let quiet_startup = self.config.quiet_startup.unwrap_or(false);
        let collapse_changelog = self.config.collapse_changelog.unwrap_or(false);
        let hide_thinking_block = self.config.hide_thinking_block.unwrap_or(false);
        let show_hardware_cursor = self.effective_show_hardware_cursor();
        let double_escape_action = self
            .config
            .double_escape_action
            .as_deref()
            .unwrap_or("tree");

        let mut output = String::new();
        let _ = writeln!(output, "Settings:");
        let _ = writeln!(
            output,
            "  theme: {} (config: {})",
            self.theme.name, theme_setting
        );
        let _ = writeln!(output, "  model: {}", session_model_line(&self.model_entry));
        let _ = writeln!(
            output,
            "  compaction: {compaction_enabled} (reserve={reserve_tokens}, keepRecent={keep_recent})"
        );
        let _ = writeln!(output, "  steeringMode: {}", steering.as_str());
        let _ = writeln!(output, "  followUpMode: {}", follow_up.as_str());
        let _ = writeln!(
            output,
            "  tools.enableEval: {} (new session)",
            bool_label(enable_eval)
        );
        let _ = writeln!(
            output,
            "  tools.enableGithub: {} (new session)",
            bool_label(enable_github)
        );
        let _ = writeln!(
            output,
            "  tools.enableSecurityScan: {} (new session)",
            bool_label(enable_security_scan)
        );
        let _ = writeln!(
            output,
            "  tools.enableSubagent: {} (new session)",
            bool_label(enable_subagent)
        );
        let _ = writeln!(
            output,
            "  extensionPolicy.defaultPermissive: {}{}",
            bool_label(default_permissive),
            if self.default_permissive_changes_require_extension_restart() {
                " (future changes apply after extension restart)"
            } else {
                ""
            }
        );
        let _ = writeln!(output, "  quietStartup: {}", bool_label(quiet_startup));
        let _ = writeln!(
            output,
            "  collapseChangelog: {}",
            bool_label(collapse_changelog)
        );
        let _ = writeln!(
            output,
            "  hideThinkingBlock: {}",
            bool_label(hide_thinking_block)
        );
        let _ = writeln!(
            output,
            "  showHardwareCursor: {}",
            bool_label(show_hardware_cursor)
        );
        let _ = writeln!(output, "  doubleEscapeAction: {double_escape_action}");
        let _ = writeln!(output, "  editorPaddingX: {}", self.editor_padding_x);
        let _ = writeln!(
            output,
            "  autocompleteMaxVisible: {}",
            self.autocomplete.max_visible
        );
        let _ = writeln!(
            output,
            "  skillCommands: {}",
            if self.config.enable_skill_commands() {
                "enabled"
            } else {
                "disabled"
            }
        );

        let _ = writeln!(output, "\nResources:");
        let _ = writeln!(output, "  skills: {}", self.resources.skills().len());
        let _ = writeln!(output, "  prompts: {}", self.resources.prompts().len());
        let _ = writeln!(output, "  themes: {}", self.resources.themes().len());

        let skill_diags = self.resources.skill_diagnostics().len();
        let prompt_diags = self.resources.prompt_diagnostics().len();
        let theme_diags = self.resources.theme_diagnostics().len();
        if skill_diags + prompt_diags + theme_diags > 0 {
            let _ = writeln!(output, "\nDiagnostics:");
            let _ = writeln!(output, "  skills: {skill_diags}");
            let _ = writeln!(output, "  prompts: {prompt_diags}");
            let _ = writeln!(output, "  themes: {theme_diags}");
        }

        output
    }

    fn default_export_path(&self, session: &Session) -> PathBuf {
        default_export_path(&self.cwd, session)
    }

    fn resolve_output_path(&self, raw: &str) -> PathBuf {
        resolve_output_path(&self.cwd, raw)
    }

    fn spawn_save_session(&self) {
        if !self.save_enabled {
            return;
        }

        let Some(owner_session_id) = self
            .session
            .try_lock()
            .ok()
            .map(|session| session.header.id.clone())
        else {
            return;
        };
        let agent = Arc::clone(&self.agent);
        let event_tx = self.event_tx.clone();
        let runtime_handle = self.runtime_handle.clone();
        let task_cx = Cx::current().unwrap_or_else(Cx::for_request);

        // Nothing spawned into a cancelled region can report: the runtime
        // cancels the task at its first await, so neither the lock failure nor
        // an enqueue ahead of it ever runs. Say so here, where a line of output
        // still reaches somewhere, instead of spawning a task that vanishes.
        // See the fuller note in `submit_continue` (bd-k01i6).
        if task_cx.is_cancel_requested() {
            tracing::warn!(
                event = "pi.interactive.save_skipped_cancelled_region",
                "session save skipped: the request was already cancelled"
            );
            return;
        }

        runtime_handle.spawn(async move {
            // Owned guard: `MutexGuard` is `!Send` (asupersync 0.3.9), and
            // `RuntimeHandle::spawn` requires the future to be `Send`.
            let mut agent_guard = match OwnedMutexGuard::lock(agent, &task_cx).await {
                Ok(guard) => guard,
                Err(err) => {
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &Cx::for_request(),
                        PiMsg::AgentError(format!("Failed to lock agent for saving: {err}")),
                    )
                    .await;
                    return;
                }
            };

            let current_session_id = agent_guard
                .handle
                .session()
                .session
                .try_lock()
                .ok()
                .map(|session| session.header.id.clone());
            if current_session_id.as_deref() != Some(owner_session_id.as_str()) {
                return;
            }
            if let Err(err) = agent_guard.handle.session_mut().persist_session().await {
                let _ = crate::interactive::enqueue_pi_event(
                    &event_tx,
                    &Cx::for_request(),
                    PiMsg::AgentError(format!("Failed to save session: {err}")),
                )
                .await;
            }
        });
    }

    fn maybe_trigger_autocomplete(&mut self) {
        if !matches!(self.agent_state, AgentState::Idle)
            || self.session_picker.is_some()
            || self.settings_ui.is_some()
        {
            self.autocomplete.close();
            return;
        }

        let text = self.input.value();
        if text.trim().is_empty() {
            self.autocomplete.close();
            return;
        }

        // Autocomplete provider expects a byte offset cursor.
        let cursor = self.input.cursor_byte_offset();
        let response = self.autocomplete.provider.suggest(&text, cursor);
        // Path completion is Tab-triggered to avoid noisy dropdowns for URL-like tokens.
        if response
            .items
            .iter()
            .all(|item| item.kind == AutocompleteItemKind::Path)
        {
            self.autocomplete.close();
            return;
        }
        self.autocomplete.open_with(response);
    }

    /// Compute the conversation viewport height based on the current UI chrome.
    ///
    /// This delegates to [`view_effective_conversation_height`] so viewport
    /// scroll math stays aligned with the rows actually rendered in `view()`.
    fn conversation_viewport_height(&self) -> usize {
        self.view_effective_conversation_height()
    }

    /// Return whether the generic "Processing..." spinner row should be shown.
    ///
    /// Once provider text/thinking deltas are streaming, that output already
    /// acts as progress feedback; suppressing the extra animated status row
    /// reduces redraw churn and visible flicker.
    const fn show_processing_status_spinner(&self) -> bool {
        if matches!(self.agent_state, AgentState::Idle) || self.current_tool.is_some() {
            return false;
        }

        let has_visible_stream_progress = !self.current_response.is_empty()
            || (self.thinking_visible && !self.current_thinking.is_empty());
        !has_visible_stream_progress
    }

    /// Return whether any spinner row is currently visible in `view()`.
    ///
    /// The spinner is rendered either for tool execution progress, or for the
    /// generic processing state before visible stream output appears.
    const fn spinner_visible(&self) -> bool {
        if matches!(self.agent_state, AgentState::Idle) {
            return false;
        }
        self.current_tool.is_some() || self.show_processing_status_spinner()
    }

    /// Return whether the normal editor input area should be visible.
    ///
    /// Keeping this in one place prevents overlay/input drift between
    /// rendering, viewport sizing, and keyboard dispatch.
    ///
    /// The editor is normally hidden while a turn is running, but an ask or
    /// approval card only ever arrives mid-turn (the tool that raised it is
    /// still executing) and is answered through this same editor. Hiding it
    /// then left the card's "enter a number" instruction pointing at nothing
    /// (gh #198): keystrokes were accepted invisibly and the card timed out.
    const fn editor_input_is_available(&self) -> bool {
        (matches!(self.agent_state, AgentState::Idle) || self.has_pending_input_card())
            && self.tree_ui.is_none()
            && self.session_picker.is_none()
            && self.settings_ui.is_none()
            && self.theme_picker.is_none()
            && self.capability_prompt.is_none()
            && self.extension_custom_overlay.is_none()
            && self.branch_picker.is_none()
            && self.model_selector.is_none()
    }

    /// Return whether a custom extension overlay should currently receive
    /// keyboard input.
    ///
    /// Higher-priority modal overlays must win when they are present;
    /// otherwise the prompt renders but can never be answered.
    const fn custom_overlay_input_is_available(&self) -> bool {
        self.extension_custom_active
            && self.tree_ui.is_none()
            && self.session_picker.is_none()
            && self.settings_ui.is_none()
            && self.theme_picker.is_none()
            && self.capability_prompt.is_none()
            && self.branch_picker.is_none()
            && self.model_selector.is_none()
    }

    /// Approximate how many rows the custom extension overlay renders.
    ///
    /// `render_extension_custom_overlay()` emits:
    /// - a leading blank spacer row plus the title row
    /// - the source row
    /// - either the waiting line or the visible frame tail
    /// - the help row
    fn extension_custom_overlay_rows(&self) -> usize {
        let Some(overlay) = self.extension_custom_overlay.as_ref() else {
            return 0;
        };

        let max_lines = self.term_height.saturating_sub(12).max(4);
        let visible_lines = overlay.lines.len().min(max_lines).max(1);
        4 + visible_lines
    }

    /// Compute the effective conversation viewport height for the current
    /// render frame, accounting for conditional chrome (scroll indicator,
    /// tool status, status message) that reduce available space.
    ///
    /// Used in [`view()`] for conversation line slicing so the total output
    /// never exceeds `term_height` rows.  The stored
    /// `conversation_viewport.height` still drives scroll-position management.
    fn view_effective_conversation_height(&self) -> usize {
        // Fixed chrome:
        // header(4) = title/model + hints + resources + spacer line
        // footer(2) = blank line + footer line
        let mut chrome: usize = 4 + 2;

        // Budget 1 row for the scroll indicator.  Slightly conservative
        // when content is short, but prevents the off-by-one that triggers
        // terminal scrolling.
        chrome += 1;

        // Tool status: "\n  spinner Running {tool} ...\n" = 2 rows.
        if self.current_tool.is_some() {
            chrome += 2;
        }

        // Status message: "\n  {status}\n" = 2 rows.
        if self.status_message.is_some() {
            chrome += 2;
        }

        // Todo footer summary: "\n  todo {summary}\n" = 2 rows.
        if self.todo_summary.is_some() {
            chrome += 2;
        }

        // Capability prompt overlay: ~8 lines (title, ext name, desc, blank, buttons, timer, help, blank).
        if self.capability_prompt.is_some() {
            chrome += 8;
        }

        // Custom extension overlay: spacer + title + source + content/help.
        chrome += self.extension_custom_overlay_rows();

        // Branch picker overlay: header + N visible branches + help line + padding.
        if let Some(ref picker) = self.branch_picker {
            let visible = picker.branches.len().min(picker.max_visible);
            chrome += 3 + visible + 2; // title + header + separator + items + help + blank
        }

        // Model selector overlay: title + config-only hint + search + separator + items + detail + help + padding.
        if let Some(ref selector) = self.model_selector {
            let visible = selector.max_visible().min(selector.filtered_len().max(1));
            // ~6 lines of chrome (title, optional hint, search, separator, detail/status, help)
            chrome += visible + 6;
        }

        // Session picker overlay: title + search + separator + items + help + padding.
        if let Some(ref picker) = self.session_picker {
            let visible = picker.sessions.len().min(picker.max_visible);
            chrome += visible + 6; // title + blank + search + separator + items + help + blank
        }

        // Settings UI overlay: title + items + help + padding.
        if let Some(ref settings) = self.settings_ui {
            let visible = settings.entries.len().min(settings.max_visible);
            chrome += visible + 5; // title + blank + items + help + blank
        }

        // Theme picker overlay: title + items + help + padding.
        if let Some(ref picker) = self.theme_picker {
            let visible = picker.items.len().min(picker.max_visible);
            chrome += visible + 5; // title + blank + items + help + blank
        }

        // Safety margin: when any overlay is active, add extra rows to absorb
        // styling escape-sequence overhead and occasional line-wrap edge cases
        // that can push content past the terminal bottom.
        let any_overlay = self.session_picker.is_some()
            || self.settings_ui.is_some()
            || self.theme_picker.is_some()
            || self.capability_prompt.is_some()
            || self.extension_custom_overlay.is_some()
            || self.branch_picker.is_some()
            || self.model_selector.is_some();
        if any_overlay {
            chrome += 2;
        }

        // Input area vs processing spinner.
        if self.editor_input_is_available() {
            // render_input: "\n  header\n" (2 rows) + input.height() rows.
            chrome += 2 + self.input.height();

            // Autocomplete dropdown chrome when open: top border(1) +
            // items(visible_count) + description(1) + pagination(1) +
            // bottom border(1) + help(1).  Budget for the dropdown so
            // the conversation viewport shrinks to make room.
            if self.autocomplete.open && !self.autocomplete.items.is_empty() {
                let visible = self
                    .autocomplete
                    .max_visible
                    .min(self.autocomplete.items.len());
                // 5 = top border + possible description + possible pagination
                //     + bottom border + help line
                chrome += visible + 5;
            }
        } else if self.show_processing_status_spinner() {
            // Processing spinner: "\n  spinner Processing...\n" = 2 rows.
            chrome += 2;
        }

        self.term_height.saturating_sub(chrome)
    }

    /// Set the input area height and recalculate the conversation viewport
    /// so the total layout fits the terminal.
    fn set_input_height(&mut self, h: usize) {
        self.input.set_height(h);
        self.resize_conversation_viewport();
    }

    /// Rebuild the conversation viewport after a height change (terminal resize or
    /// input area growth). Preserves mouse-wheel settings and scroll position.
    fn resize_conversation_viewport(&mut self) {
        let follow_tail = self.follow_stream_tail;
        let saved_offset = self.conversation_viewport.y_offset();
        let viewport_height = self.conversation_viewport_height();
        let mut viewport = Viewport::new(self.term_width.saturating_sub(2), viewport_height);
        viewport.mouse_wheel_enabled = true;
        viewport.mouse_wheel_delta = 1;
        self.conversation_viewport = viewport;
        if follow_tail {
            self.scroll_to_bottom();
        } else {
            // Issue #206: a resize (or input-area growth, which routes here
            // too) used to snap the view to the bottom unconditionally,
            // throwing away the user's reading position. Rebuild the content
            // at the new size, then restore the offset — set_y_offset clamps
            // to the new maximum, so a shrunken viewport stays in range.
            self.refresh_conversation_viewport(false);
            self.conversation_viewport.set_y_offset(saved_offset);
        }
    }

    pub fn set_terminal_size(&mut self, width: usize, height: usize) {
        let test_mode = std::env::var_os("PI_TEST_MODE").is_some();
        let previous_height = self.term_height;
        self.term_width = width.max(1);
        self.term_height = height.max(1);
        self.input
            .set_width(self.term_width.saturating_sub(5 + self.editor_padding_x));

        if !test_mode
            && self.term_height < previous_height
            && self.config.terminal_clear_on_shrink()
        {
            let _ = crossterm::execute!(
                std::io::stdout(),
                terminal::Clear(terminal::ClearType::Purge)
            );
        }

        self.message_render_cache.invalidate_all();
        self.resize_conversation_viewport();

        // Adapt open overlay pickers to the new terminal height.
        let max_vis = overlay_max_visible(self.term_height);
        if let Some(ref mut selector) = self.model_selector {
            selector.set_max_visible(max_vis);
        }
        if let Some(ref mut picker) = self.session_picker {
            picker.max_visible = max_vis;
        }
        if let Some(ref mut settings) = self.settings_ui {
            settings.max_visible = max_vis;
        }
        if let Some(ref mut picker) = self.theme_picker {
            picker.max_visible = max_vis;
        }
        if let Some(ref mut picker) = self.branch_picker {
            picker.max_visible = max_vis;
        }
    }

    fn accept_autocomplete(&mut self, item: &AutocompleteItem) {
        let text = self.input.value();
        let range = self.autocomplete.replace_range.clone();

        // Guard against stale range if editor content changed since autocomplete was triggered.
        let mut start = range.start.min(text.len());
        while start > 0 && !text.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = range.end.min(text.len()).max(start);
        while end < text.len() && !text.is_char_boundary(end) {
            end += 1;
        }

        let mut new_text = String::with_capacity(text.len().saturating_add(item.insert.len()));
        new_text.push_str(&text[..start]);
        new_text.push_str(&item.insert);
        new_text.push_str(&text[end..]);

        self.input.set_value(&new_text);
        self.input.cursor_end();
    }

    fn extract_file_references(&mut self, message: &str) -> (String, Vec<String>) {
        let cwd = &self.cwd;
        let provider = &mut self.autocomplete.provider;
        file_refs::extract_file_references(message, |path| {
            provider
                .resolve_file_ref(path)
                .or_else(|| {
                    resolve_read_path(path, cwd)
                        .exists()
                        .then(|| path.to_string())
                })
                .filter(|resolved| !names_an_empty_file(&resolve_read_path(resolved, cwd)))
        })
    }

    #[allow(clippy::too_many_lines)]
    fn load_session_from_path(&mut self, path: &str) -> Option<Cmd> {
        if let Some(reason) = self.session_transition_blocker() {
            self.status_message = Some(reason.to_string());
            return None;
        }

        let path = path.to_string();
        let runtime_cwd = self.cwd.clone();
        let session = Arc::clone(&self.session);
        let agent = Arc::clone(&self.agent);
        let admission = self.session_action_admission.clone();
        let extensions = self.extensions.clone();
        let event_tx = self.event_tx.clone();
        let runtime_handle = self.runtime_handle.clone();

        let (session_dir, previous_session_file) = {
            let Ok(guard) = self.session.try_lock() else {
                self.status_message = Some("Session busy; try again".to_string());
                return None;
            };
            (
                guard.session_dir.clone(),
                guard.path.as_ref().map(|p| p.display().to_string()),
            )
        };

        self.agent_state = AgentState::Processing;
        self.status_message = Some("Loading session...".to_string());

        let task_cx = Cx::current().unwrap_or_else(Cx::for_request);
        runtime_handle.spawn(async move {
            if let Some(manager) = extensions.clone() {
                let cancelled = manager
                    .dispatch_cancellable_event(
                        ExtensionEventName::SessionBeforeSwitch,
                        Some(json!({
                            "reason": "resume",
                            "targetSessionFile": path.clone(),
                        })),
                        EXTENSION_EVENT_TIMEOUT_MS,
                    )
                    .await
                    .unwrap_or(false);
                if cancelled {
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &task_cx,
                        PiMsg::System("Session switch cancelled by extension".to_string()),
                    )
                    .await;
                    return;
                }
            }

            let mut loaded_session = match crate::session_workdir::open_session_for_runtime(
                std::path::Path::new(&path),
                &runtime_cwd,
            )
            .await
            {
                Ok(session) => session,
                Err(err) => {
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &task_cx,
                        PiMsg::AgentError(format!("Failed to open session: {err}")),
                    )
                    .await;
                    return;
                }
            };
            let new_session_id = loaded_session.header.id.clone();
            loaded_session.session_dir = session_dir;

            let messages_for_agent = loaded_session.to_messages_for_current_path();
            let (messages, usage) = conversation_from_session(&loaded_session);
            let service_warning = match Self::try_install_session(
                &session,
                &agent,
                &admission,
                loaded_session,
                messages_for_agent,
                None,
                false,
            )
            .await
            {
                Ok(warning) => warning,
                Err(err) => {
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &task_cx,
                        PiMsg::AgentError(err.to_string()),
                    )
                    .await;
                    return;
                }
            };

            let _ = crate::interactive::enqueue_pi_event(
                &event_tx,
                &task_cx,
                PiMsg::ConversationReset {
                    session_id: new_session_id.clone(),
                    messages,
                    usage,
                    status: Some("Session resumed".to_string()),
                },
            )
            .await;

            if let Some(message) = service_warning {
                let _ = crate::interactive::enqueue_pi_event(
                    &event_tx,
                    &task_cx,
                    PiMsg::SessionSystemNote {
                        owner_session_id: new_session_id.clone(),
                        message,
                    },
                )
                .await;
            }

            if let Some(manager) = extensions {
                let _ = manager
                    .dispatch_event(
                        ExtensionEventName::SessionSwitch,
                        Some(json!({
                            "reason": "resume",
                            "previousSessionFile": previous_session_file,
                            "targetSessionFile": path,
                            "sessionId": new_session_id,
                        })),
                    )
                    .await;
            }
        });

        None
    }
}

const fn bool_label(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

/// Own service admission from the first poll, including startup failures and
/// cancellation before the terminal or its asynchronous cleanup can run.
struct ClassicServiceRegistryGuard(Option<crate::hub::ServiceOwner>);

impl ClassicServiceRegistryGuard {
    fn retire(&mut self) -> crate::error::Result<crate::hub::ServiceShutdown> {
        let owner = self.0.take().ok_or_else(|| {
            crate::error::Error::session("Classic service registry is already retired")
        })?;
        crate::hub::begin_registry_shutdown(&owner)
    }
}

impl Drop for ClassicServiceRegistryGuard {
    fn drop(&mut self) {
        if let Some(owner) = self.0.take()
            && let Err(error) = crate::hub::begin_registry_shutdown(&owner)
        {
            tracing::warn!(event = "classic.session.service_retirement_failed", %error);
        }
    }
}

async fn finish_classic_service_cleanup(
    shutdown: crate::error::Result<crate::hub::ServiceShutdown>,
) -> anyhow::Result<()> {
    let result = match shutdown {
        Ok(shutdown) => shutdown.finish().await.map(|_| ()),
        Err(error) => Err(error),
    };
    result.map_err(|error| {
        tracing::warn!(event = "classic.session.service_cleanup_failed", %error);
        anyhow::anyhow!("Classic hub service cleanup was incomplete: {error}")
    })
}

/// Run the interactive mode.
#[allow(
    clippy::future_not_send,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
pub async fn run_interactive(
    agent_session: AgentSession,
    config: Config,
    model_entry: ModelEntry,
    model_scope: Vec<ModelEntry>,
    available_models: Vec<ModelEntry>,
    title_client: Option<Arc<crate::session_title::TitleClient>>,
    pending_inputs: Vec<PendingInput>,
    save_enabled: bool,
    resources: ResourceLoader,
    resource_cli: ResourceCliOptions,
    package_manager: PackageManager,
    workspace_trust_guard: Option<crate::workspace_trust::WorkspaceTrustGuard>,
    cwd: PathBuf,
    runtime_handle: RuntimeHandle,
    workspace: WorkspaceHandle,
    ask_tool: Option<crate::ask::AskTool>,
    btw_client: Option<Arc<pi::btw::BtwClient>>,
    btw_factory: Option<pi::btw::BtwClientFactory>,
    mcp_manager: Option<std::sync::Arc<crate::mcp::McpManager>>,
    failover: Option<crate::sdk::FailoverOptions>,
) -> anyhow::Result<()> {
    let mut service_registry =
        ClassicServiceRegistryGuard(Some(agent_session.agent.service_owner("")));
    let session = Arc::clone(&agent_session.session);
    let extensions = agent_session
        .extensions
        .as_ref()
        .map(|region| region.manager().clone());
    // Resolve the initial transcript before taking ownership of the terminal
    // or installing request/reply bridges. A lock failure can therefore
    // return normally without leaving the cursor hidden or UI senders open.
    let (messages, usage) = {
        let cx = Cx::for_request();
        let guard = match session.lock(&cx).await {
            Ok(guard) => guard,
            Err(error) => {
                let service_shutdown = service_registry.retire();
                if let Some(region) = &agent_session.extensions {
                    region.shutdown().await;
                }
                let _ = finish_classic_service_cleanup(service_shutdown).await;
                return Err(anyhow::anyhow!("Failed to lock session: {error}"));
            }
        };
        conversation_from_session(&guard)
    };

    let should_check_for_updates = config.should_check_for_updates();
    let show_hardware_cursor = config
        .show_hardware_cursor
        .unwrap_or_else(|| std::env::var("PI_HARDWARE_CURSOR").is_ok_and(|val| val == "1"));
    // Mouse capture defaults ON (preserves existing in-app wheel-scroll
    // behaviour). Users on Windows/CMD/Windows Terminal can opt out via
    // `--no-mouse-capture`, `disable_mouse_capture: true` in settings, or
    // `PI_NO_MOUSE_CAPTURE=1` env var to restore terminal-native click-to-
    // select / right-click-paste / Shift-Insert. See pi_agent_rust#78 for
    // the OAuth-flow copy-out problem this solves.
    let disable_mouse_capture = config
        .disable_mouse_capture
        .unwrap_or_else(|| std::env::var("PI_NO_MOUSE_CAPTURE").is_ok_and(|val| val == "1"));
    let mut stdout = std::io::stdout();
    if show_hardware_cursor {
        let _ = crossterm::execute!(stdout, cursor::Show);
    } else {
        let _ = crossterm::execute!(stdout, cursor::Hide);
    }

    let (event_tx, mut event_rx) = mpsc::channel::<PiMsg>(1024);
    let shutdown_event_tx = event_tx.clone();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel::<Message>();

    let ui_bridge_cx = Cx::current().unwrap_or_else(Cx::for_request);
    runtime_handle.spawn(async move {
        while let Ok(msg) = event_rx.recv(&ui_bridge_cx).await {
            if matches!(msg, PiMsg::UiShutdown) {
                break;
            }
            let _ = ui_tx.send(Message::new(msg));
        }
    });

    if should_check_for_updates {
        runtime_handle.spawn(async move {
            let client = crate::http::client::Client::new();
            let _ = crate::version_check::refresh_cache_if_stale(&client).await;
        });
    }

    let terminal_extensions = extensions.clone();
    let terminal_ask_tool = ask_tool.clone();

    // Ask-tool picker bridge (bd-cv653.3.8): requests flow through a channel
    // into the UI loop; answers return via AskTool::respond_ui, mirroring the
    // extension-UI request/response flow below.
    if let Some(ask) = &ask_tool {
        let (ask_ui_tx, mut ask_ui_rx) = mpsc::channel::<crate::ask::AskUiRequest>(4);
        ask.install_channel_ui(ask_ui_tx);
        let ask_forwarder = ask.clone();
        let ask_event_tx = event_tx.clone();
        let ask_ui_cx = Cx::current().unwrap_or_else(Cx::for_request);
        runtime_handle.spawn(async move {
            while let Ok(request) = ask_ui_rx.recv(&ask_ui_cx).await {
                let request_id = request.id.clone();
                ask_forwarder.try_forward_channel_ui_request(&request_id, || {
                    ask_event_tx.try_send(PiMsg::AskUiRequest(request)).is_ok()
                });
            }
        });
    }

    if let Some(manager) = &extensions {
        let (extension_ui_tx, mut extension_ui_rx) = mpsc::channel::<ExtensionUiRequest>(64);
        manager.set_ui_sender(extension_ui_tx);

        let extension_ui_manager = manager.clone();
        let extension_event_tx = event_tx.clone();
        let extension_ui_cx = Cx::current().unwrap_or_else(Cx::for_request);
        runtime_handle.spawn(async move {
            while let Ok(request) = extension_ui_rx.recv(&extension_ui_cx).await {
                if request.expects_response()
                    && !extension_ui_manager.ui_request_is_pending(&request.id)
                {
                    continue;
                }
                if !enqueue_pi_event(
                    &extension_event_tx,
                    &extension_ui_cx,
                    PiMsg::ExtensionUiRequest(request),
                )
                .await
                {
                    break;
                }
            }
        });
    }

    // Build the bubbletea program. Mouse capture is conditional: ON by
    // default (so in-app mouse-wheel scrolling routes to the TUI), but
    // disabled when the user opts out via --no-mouse-capture / settings /
    // PI_NO_MOUSE_CAPTURE so terminal-native copy/paste keeps working
    // (Windows-specific UX win — see pi_agent_rust#78). When disabled,
    // users scroll with Page Up/Down or arrow keys instead.
    let shutdown_owner;
    let program_result = {
        let mut app = Box::new(PiApp::from_agent_session(
            agent_session,
            config,
            resources,
            resource_cli,
            cwd,
            model_entry,
            model_scope,
            available_models,
            title_client,
            pending_inputs,
            event_tx,
            runtime_handle,
            save_enabled,
            true,
            None,
            messages,
            usage,
            mcp_manager,
            failover,
        ));
        // Keep the actual AgentSession/ExtensionRegion alive until async
        // shutdown finishes, even after the terminal program drops PiApp.
        shutdown_owner = Arc::clone(&app.agent);
        // Retain the actual launch admission so `/reload` cannot resolve
        // changed project packages under a stale trust decision.
        app.set_reload_package_manager(package_manager, workspace_trust_guard);
        app.ask_tool = ask_tool;
        // The live multi-root handle must reach the app (bd-cv653.3.12) —
        // without it /add-dir, @-file scope, and autocomplete run on a
        // disconnected default handle.
        app.set_workspace(workspace);
        if let Some(client) = btw_client {
            app.set_btw_client(client);
        }
        if let Some(factory) = btw_factory {
            app.set_btw_factory(factory);
        }
        app.program_status.start();
        app.program_resume.start(true, false, disable_mouse_capture);
        app.refresh_program_resume();
        let mut program = Program::new(app)
            .with_alt_screen()
            .with_input_receiver(ui_rx);
        if !disable_mouse_capture {
            program = program.with_mouse_all_motion();
        }
        // Divert tracing output away from the terminal while the TUI owns it
        // (bd-trkef): stderr writes would be painted into the alt-screen
        // frame and corrupt the transcript. Restored on drop, even on error.
        let _log_guard = crate::tui::TuiLogRedirectGuard::begin();
        program.run()
    };

    // Fence the entire consumed registry before asynchronous cleanup yields.
    // Retained tool clones cannot start services after the terminal is gone.
    let service_shutdown = service_registry.retire();

    // Terminally close both request/reply surfaces before bridge teardown.
    // This runs on normal exit and on `Program::run` errors, so outstanding
    // tool/extension futures cannot wait for a UI that no longer exists.
    if let Some(ask_tool) = &terminal_ask_tool {
        ask_tool.close_channel_ui();
    }
    if let Some(manager) = &terminal_extensions {
        manager.close_ui_sender_and_cancel_pending();
        let _ = manager
            .dispatch_event(ExtensionEventName::SessionShutdown, None)
            .await;
        if !manager
            .shutdown(ExtensionManager::DEFAULT_CLEANUP_BUDGET)
            .await
        {
            tracing::warn!("classic extension shutdown exceeded its cleanup budget");
        }
    }
    let service_result = finish_classic_service_cleanup(service_shutdown).await;
    drop(shutdown_owner);

    // Tell the async bridge to exit promptly even if some background task still
    // holds an event sender clone after the TUI has already shut down.
    // Use a fresh cleanup scope so bridge teardown still runs even if the ambient
    // interactive context is already cancelled while exiting.
    let shutdown_cx = Cx::for_request();
    enqueue_ui_shutdown(&shutdown_event_tx, &shutdown_cx).await;

    let _ = crossterm::execute!(std::io::stdout(), cursor::Show);
    program_result?;
    service_result?;
    println!("Goodbye!");
    Ok(())
}

pub(crate) async fn enqueue_pi_event(event_tx: &mpsc::Sender<PiMsg>, cx: &Cx, msg: PiMsg) -> bool {
    event_tx.send(cx, msg).await.is_ok()
}

pub(crate) async fn enqueue_ui_shutdown(event_tx: &mpsc::Sender<PiMsg>, cx: &Cx) {
    let _ = enqueue_pi_event(event_tx, cx, PiMsg::UiShutdown).await;
}

/// In-flight ask card (bd-cv653.3.8): one question shown at a time,
/// accumulating answers until the request completes or is cancelled.
#[derive(Debug, Clone)]
pub(crate) struct ActiveAskCard {
    pub(crate) request: crate::ask::AskUiRequest,
    pub(crate) question_index: usize,
    pub(crate) answers: Vec<crate::ask::AskAnswer>,
    /// Focused option, distinct from a reply typed into the editor.
    pub(crate) selected: usize,
    /// Multi-select choices kept in option order on confirmation.
    pub(crate) checked: Vec<usize>,
    /// Transcript entry to update on arrow moves.
    pub(crate) message_index: usize,
}

/// The focused row for a generic extension confirmation/selection prompt.
/// Never share focus across requests: a retired approval may not influence
/// the next modal promoted by the FIFO input-card queue.
#[derive(Debug, Clone)]
pub(crate) struct ActiveExtensionNavigation {
    pub(crate) request_id: String,
    pub(crate) selected: usize,
    pub(crate) message_index: usize,
}

/// Which kind of input card currently owns the editor (bd-1qol9).
///
/// Exactly one may be active at a time; `PiApp::input_card_order` preserves
/// global arrival order across both kinds so answers can never reorder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputCardKind {
    Ask,
    Extension,
}

impl TerminalStatus {
    pub(crate) fn for_card(
        ask: Option<&crate::ask::AskQuestion>,
        extension: Option<&ExtensionUiRequest>,
    ) -> Option<Self> {
        if let Some(question) = ask {
            // approval_handler_via_ask gives native tool approvals this ID.
            return Some(
                if question
                    .id
                    .as_deref()
                    .is_some_and(|id| id.starts_with("approval:"))
                {
                    Self::Permission
                } else {
                    Self::Question
                },
            );
        }
        extension.map(|request| {
            if request.is_capability_prompt() || request.method == "confirm" {
                Self::Permission
            } else {
                Self::Question
            }
        })
    }

    pub(crate) const fn after_turn(reason: StopReason, has_error: bool) -> Self {
        match reason {
            StopReason::Aborted => Self::Idle,
            StopReason::Error => Self::Error,
            _ if has_error => Self::Error,
            _ => Self::Done,
        }
    }
}

/// Custom message types for async agent events.
/// What the FTUI powerline status line shows (OMP-style: display name, not
/// the provider/id identity), captured by the driver after every command.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FtuiStatusSnapshot {
    /// The model's display label: catalog/`models.json` name, else the id.
    pub model: String,
    pub thinking: Option<String>,
    /// Plan mode (`act` when off).
    pub mode: String,
    pub cwd: String,
    pub vcs: Option<String>,
    /// Last prompt's context use as a percentage of the model's window.
    pub context_pct: u8,
    pub cost_usd: f64,
    pub tokens: u64,
    pub session_name: String,
}

#[derive(Debug, Clone)]
pub enum PiMsg {
    /// Agent started processing.
    AgentStart,
    /// Delimits assistant output so a retry discards only the incomplete
    /// response, preserving output from completed tool cycles in the turn.
    AssistantMessageStart,
    /// Automatic provider recovery is visible without marking the turn idle.
    ProviderRecovery {
        message: String,
        model: Option<(String, String)>,
        discard_incomplete: bool,
    },
    /// Trigger processing of the next queued input (CLI startup messages).
    RunPending,
    /// Enqueue an input only while its originating session remains current.
    EnqueuePendingInput {
        session_id: String,
        input: PendingInput,
    },
    /// Internal: shut down the async→UI message bridge (used for clean exit).
    UiShutdown,
    /// Host-driven terminal (tab) title update (issue #200). Emitted by
    /// driver commands (`/name`, `/resume`, `/new`) for surfaces whose
    /// renderer cannot embed OSC sequences in frame content (ftui); the
    /// charmed stack ignores it because its header re-emits the title every
    /// frame.
    TerminalTitle(String),
    /// Exact accepted persistence metadata for the foreground terminal.
    /// The classic UI reads its shared session directly.
    TerminalResume {
        session_id: String,
        path: Option<PathBuf>,
        cwd: PathBuf,
        approval_mode: Option<crate::approval::ApprovalMode>,
    },
    /// FTUI `/login` state (the charmed stack keeps its own pending login and
    /// ignores this). `Some(provider)` routes the next submitted line to the
    /// login as a code or key, never echoed into the transcript; `None` ends
    /// that. `accepts_empty_input` is true for device flows, where a bare
    /// Enter polls.
    LoginPending {
        provider: Option<String>,
        accepts_empty_input: bool,
    },
    /// FTUI status-line snapshot from the driver, which owns the session
    /// state the line shows. The charmed stack renders its own and ignores
    /// this.
    StatusSnapshot(FtuiStatusSnapshot),
    /// Saved/effective preferences for the default stack's settings editor.
    /// `changed` names the only live display preference to update.
    #[cfg(feature = "ftui")]
    Settings {
        snapshot: crate::interactive_ftui::SettingsSnapshot,
        changed: Option<crate::interactive_ftui::SettingsKey>,
    },
    /// The user messages on the current path, oldest first, as
    /// `(summary, entry id)`, for the FTUI's `/branch` and double-Esc picker.
    /// `fork` means the pick forks a new session instead of rewinding in
    /// place. The charmed stack ignores it.
    MessagePicker {
        fork: bool,
        messages: Vec<(String, String)>,
    },
    /// Periodic autocomplete refresh tick (background file index).
    AutocompleteRefresh,
    /// Replacement completion catalog (issue #208). The ftui driver sends it
    /// once its session exists, so extension-contributed commands join the
    /// built-in list; the charmed stack builds its catalog inline and
    /// ignores this.
    AutocompleteCatalog(crate::autocomplete::AutocompleteCatalog),
    /// Live model identities and display names after extension registration or
    /// session replacement. No credentials or provider options enter the UI.
    ModelCatalog(Vec<(String, String)>),
    /// Atomically replace reloaded prompt/skill bodies and their completion
    /// catalog. Side-command routing must use the same loader as the driver.
    ResourcesReloadedWithCatalog {
        resources: Box<crate::resources::ResourceLoader>,
        catalog: crate::autocomplete::AutocompleteCatalog,
    },
    /// Text delta from assistant.
    TextDelta(String),
    /// Thinking delta from assistant.
    ThinkingDelta(String),
    /// Tool execution started.
    ToolStart { name: String, tool_id: String },
    /// Human-readable summary of the running tool's invocation (e.g. the bash
    /// command line). Sent immediately after `ToolStart` when derivable.
    ToolInvocation { tool_id: String, summary: String },
    /// Tool execution update (streaming output).
    ToolUpdate {
        name: String,
        tool_id: String,
        content: Vec<ContentBlock>,
        details: Option<Value>,
    },
    /// FTUI's operation-owned lifecycle and bounded progress mailbox.
    /// Progress replaces a mailbox snapshot without entering the driver
    /// queue. The classic interface uses its own stream batcher.
    #[cfg(feature = "ftui")]
    FtuiToolProgress(crate::interactive_ftui::tool_progress::Event),
    /// An accepted out:// write. It is assistant prose within the current
    /// turn, not a task completion or a tool-output preview.
    InterimResponse { tool_id: String, text: String },
    /// Tool execution ended. `output` carries an OPTIONAL size-capped text
    /// preview of the tool result (bd-cv653.9.2 diff cards); `None` when
    /// the surface folds output elsewhere (e.g. the ftui bash flow).
    /// `Some("")` is an authoritative empty result that clears a live preview.
    ToolEnd {
        name: String,
        tool_id: String,
        is_error: bool,
        output: Option<String>,
    },
    /// Session todo list changed (bd-cv653.3.9). Carries the compact
    /// `todo_list.v1` summary line for the footer; `None` clears it.
    TodoSummary { summary: Option<String> },
    /// The ask tool needs the user to answer question cards (bd-cv653.3.8).
    AskUiRequest(crate::ask::AskUiRequest),
    /// Agent finished with final message.
    AgentDone {
        usage: Option<Usage>,
        stop_reason: StopReason,
        error_message: Option<String>,
    },
    /// A durably completed turn stopped at its time cap; queued input stays paused.
    AgentTimeCap {
        usage: Option<Usage>,
        message: String,
    },
    /// A background title was durably installed. The UI only acknowledges
    /// it while the same session and name remain current.
    SessionTitleSuggestion {
        owner_session_id: String,
        title: String,
    },
    /// Agent error.
    AgentError(String),
    /// Drain one retained credential revision; stale retry events are inert.
    CredentialUpdated { request_id: String },
    /// Non-error system message.
    System(String),
    /// System note that does not mutate agent state (safe during streaming).
    SystemNote(String),
    /// Session-bound system note; discarded if its origin is no longer current.
    SessionSystemNote {
        owner_session_id: String,
        message: String,
    },
    /// A durable async selection completed. Read the owning session's current
    /// model when delivered, so an older completion cannot overwrite a newer
    /// selection or relabel a replacement session.
    SessionModelChanged {
        owner_session_id: String,
        message: String,
    },
    /// A manual model transaction finished; only its retained UI request may
    /// refresh the displayed selection. It never owns an agent turn's state.
    ModelSelectionFinished {
        request_id: String,
        error: Option<String>,
    },
    /// Only the classic plan request that owns this session may settle its UI.
    PlanCommandFinished {
        owner_session_id: String,
        request_id: String,
        message: String,
    },
    /// Classic terminal review completion, scoped to its session and request.
    ReviewFinished {
        owner_session_id: String,
        request_id: String,
        message: String,
    },
    /// A classic goal releases foreground admission only after all native
    /// prompts, journal persistence and its final report have settled.
    GoalFinished {
        request_id: String,
        owner_session_id: String,
        message: String,
        pending: Vec<crate::session_control::PendingInput>,
    },
    /// Only the matching operator request can end an MCP authentication wait.
    McpAuthFinished { request_id: String, message: String },
    /// A terminal handoff reply can settle only the request that admitted it.
    HandoffFinished {
        request_id: String,
        event: Box<Self>,
    },
    /// Only the matching FTUI compaction may release its operation owner.
    CompactionFinished {
        request_id: String,
        event: Box<Self>,
    },
    /// The FTUI Bash request owns its lane until execution and history work end.
    BashFinished { request_id: String },
    /// Update last user message content (input transform/redaction).
    UpdateLastUserMessage(String),
    /// Display driver-submitted input that did not pass through the editor.
    /// Startup prompts use this once, before the corresponding agent turn.
    UserInputSubmitted {
        owner_session_id: String,
        text: String,
        /// Authored input only; display text may include generated file bodies.
        history_text: String,
    },
    /// Bash command result (non-agent). The run is already recorded in the
    /// session; this only shows it.
    BashResult { display: String },
    /// Async OAuth device flow start
    OAuthDeviceFlowStarted {
        attempt_id: String,
        provider: String,
        device_code: String,
        user_code: String,
        verification_uri: String,
        expires_in: u64,
    },
    /// Only the login that admitted this work may settle or retry it.
    LoginFinished {
        attempt_id: String,
        error: Option<String>,
        retry: bool,
    },
    /// Replace conversation state from session (compaction/fork).
    ConversationReset {
        session_id: String,
        messages: Vec<ConversationMessage>,
        usage: Usage,
        status: Option<String>,
    },
    /// Classic `/retry` committed the sibling leaf; reset UI from Session
    /// and enqueue the abandoned prompt without slash-command reparse.
    RetryCommitted {
        session_id: String,
        messages: Vec<ConversationMessage>,
        usage: Usage,
        text: String,
        status: Option<String>,
    },
    /// The classic UI owns resubmission, so it receives the exact retry
    /// payload. The FTUI driver owns its payload and sends a display projection.
    RetryContentCommitted {
        session_id: String,
        messages: Vec<ConversationMessage>,
        usage: Usage,
        content: UserContent,
        status: Option<String>,
    },
    /// Set the editor contents (used by /tree selection of user/custom messages).
    SetEditorText {
        owner_session_id: String,
        text: String,
    },
    /// The selected fork message stays native until an explicit resubmission.
    RestoreForkInput {
        owner_session_id: String,
        branch_anchor: Option<String>,
        text: String,
        content: Vec<ContentBlock>,
    },
    /// Wake the composer; returned fork payloads live in its lossless inbox.
    ForkInputReady,
    /// Retain prepared FTUI input for explicit review without re-reading files.
    #[cfg(feature = "ftui")]
    RestorePreparedInput(crate::interactive_ftui::RestoredInput),
    /// Retire only the recovered input whose native lifecycle has settled.
    #[cfg(feature = "ftui")]
    PreparedInputFinished { request_id: uuid::Uuid },
    /// Return unclaimed turn input without replacing a newer editor draft.
    RestorePendingInput {
        owner_session_id: String,
        text: String,
    },
    /// Open the session tree selector (async from extension hooks).
    OpenTree {
        owner_session_id: String,
        initial_selected_id: Option<String>,
        label: Option<String>,
    },
    /// Internal bounded retry for a session-scoped event whose authoritative
    /// Session lock was transiently busy. The boxed event is always the
    /// original owner-tagged event, never another retry envelope.
    SessionEventRetry {
        event: Box<Self>,
        attempts_remaining: u8,
    },
    /// Reloaded skills/prompts/themes/extensions.
    ResourcesReloaded {
        resources: ResourceLoader,
        status: String,
        diagnostics: Option<String>,
    },
    /// Extension UI request (select/confirm/input/editor/custom/notify).
    ExtensionUiRequest(ExtensionUiRequest),
    /// A driver-owned request with an authority token checked before input.
    ExtensionUiRequestTracked {
        request: ExtensionUiRequest,
        pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    /// A response-bearing extension request no longer has a live waiter.
    ExtensionUiRequestRetired { id: String },
    /// Periodic redraw or final deadline wake for one capability prompt.
    ///
    /// Carries request, prompt, and timer generations so late or duplicated
    /// wakes cannot resolve or rearm a replacement timer/overlay.
    CapabilityPromptTick {
        id: String,
        generation: u64,
        timer_generation: u64,
    },
    /// Extension command finished execution.
    ExtensionCommandDone {
        command: String,
        display: String,
        is_error: bool,
    },
    /// Poll the callback receiver retained by one live login owner.
    OAuthCallbackPoll { attempt_id: String },
    /// A browser redirect can only supply the OAuth attempt that opened it.
    OAuthCallbackReceived {
        attempt_id: String,
        callback_url: String,
    },
}

/// Retry a contended session-scoped UI event with at most 80 deliberate 25 ms
/// sleeps. Scheduler and queue delays are outside this budget, so this bounds
/// retry work rather than wall-clock age; exhaustion remains observable.
pub(super) const SESSION_EVENT_LOCK_RETRY_ATTEMPTS: u8 = 80;
const SESSION_EVENT_LOCK_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

pub(super) fn session_event_retry_cmd(event: PiMsg, attempts_remaining: u8) -> Option<Cmd> {
    let next_attempts = attempts_remaining.checked_sub(1)?;
    Some(Cmd::blocking(move || {
        std::thread::sleep(SESSION_EVENT_LOCK_RETRY_DELAY);
        Message::new(PiMsg::SessionEventRetry {
            event: Box::new(event),
            attempts_remaining: next_attempts,
        })
    }))
}

/// Read the current git branch from `.git/HEAD` in the given directory.
///
/// Returns `Some("branch-name")` for a normal branch,
/// `Some("abc1234")` (7-char short SHA) for detached HEAD,
/// or `None` if not in a git repo or `.git/HEAD` is unreadable.
fn read_git_branch(cwd: &Path) -> Option<String> {
    let git_head = find_git_head_path(cwd)?;
    let content = std::fs::read_to_string(git_head).ok()?;
    let content = content.trim();
    content.strip_prefix("ref: refs/heads/").map_or_else(
        || {
            // Detached HEAD — show short SHA
            (content.len() >= 7 && content.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| content[..7].to_string())
        },
        |ref_path| Some(ref_path.to_string()),
    )
}

/// Return whether any ancestor of `cwd` (or `cwd` itself) contains a `.jj`
/// directory. Walks up the tree; no subprocess cost.
fn is_inside_jj_repo(cwd: &Path) -> bool {
    let mut current = cwd.to_path_buf();
    loop {
        if current.join(".jj").is_dir() {
            return true;
        }
        if !current.pop() {
            return false;
        }
    }
}

/// Read the current jj working-copy change via `jj log`, if we are inside
/// a jj repo and the `jj` binary is available. Returns a short display
/// string like `"jj:abc12345 feat: description"`, or `None` if the probe
/// fails for any reason — in which case the caller should fall back to
/// `read_git_branch`.
///
/// We check for `.jj` on disk first so that on the vastly more common
/// pure-git repo we never even fork a subprocess.
fn read_jj_change(cwd: &Path) -> Option<String> {
    if !is_inside_jj_repo(cwd) {
        return None;
    }

    let output = std::process::Command::new("jj")
        .env_remove("OSC7577_TOKEN")
        .args([
            "log",
            "-r",
            "@",
            "--no-graph",
            "--template",
            r#"change_id.short(8) ++ " " ++ description.first_line()"#,
        ])
        .current_dir(cwd)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let line = String::from_utf8(output.stdout).ok()?;
    let line = line.trim();
    if line.is_empty() {
        return None;
    }

    // Prefix so jj context is visually distinct from a bare git branch
    // name in the status bar (useful in colocated repos).
    Some(format!("jj:{line}"))
}

/// Save the clipboard's image as a temporary PNG and return an `@file`
/// reference to it for the editor, as ctrl+v does on the classic stack.
/// `None` when the clipboard holds no image (or clipboard support is off).
pub(crate) fn paste_clipboard_image_ref() -> Option<String> {
    let path = PiApp::paste_image_from_clipboard()?;
    Some(format_file_ref(&path.display().to_string()))
}

/// What to show for a model (gh #214): its models.json `name` when one is set
/// and differs from the id, else `provider/id`. Display only: selection,
/// cycling, and lookups keep using `provider/id`.
pub(crate) fn model_display_label(entry: &ModelEntry) -> String {
    let name = entry.model.name.trim();
    if name.is_empty() || name == entry.model.id {
        format!("{}/{}", entry.model.provider, entry.model.id)
    } else {
        name.to_string()
    }
}

/// A model for `/session`-style listings: the display name with the
/// `provider/id` it resolves to, or just `provider/id` when there is no
/// distinct name.
pub(crate) fn session_model_line(entry: &ModelEntry) -> String {
    let identity = format!("{}/{}", entry.model.provider, entry.model.id);
    let display = model_display_label(entry);
    if display == identity {
        identity
    } else {
        format!("{display} ({identity})")
    }
}

/// Read VCS info for the interactive status bar: prefers jj in colocated
/// repos (where both `.jj` and `.git` exist) so the status bar reflects
/// the VCS the user is actually driving, and falls back to the git
/// branch name in pure-git repos. Returns `None` when neither is
/// detectable.
pub(crate) fn read_vcs_info(cwd: &Path) -> Option<String> {
    read_jj_change(cwd).or_else(|| read_git_branch(cwd))
}

fn find_git_head_path(cwd: &Path) -> Option<PathBuf> {
    let mut current = cwd.to_path_buf();
    loop {
        let dot_git = current.join(".git");
        if let Some(git_head) = resolve_git_head_path(&dot_git) {
            return Some(git_head);
        }
        if !current.pop() {
            return None;
        }
    }
}

fn resolve_git_head_path(dot_git: &Path) -> Option<PathBuf> {
    if dot_git.is_dir() {
        let head = dot_git.join("HEAD");
        return head.is_file().then_some(head);
    }

    if dot_git.is_file() {
        let dot_git_contents = std::fs::read_to_string(dot_git).ok()?;
        let gitdir = dot_git_contents
            .trim()
            .strip_prefix("gitdir:")
            .map(str::trim)?;
        if gitdir.is_empty() {
            return None;
        }
        let resolved_gitdir = Path::new(gitdir);
        let resolved_gitdir = if resolved_gitdir.is_absolute() {
            resolved_gitdir.to_path_buf()
        } else {
            dot_git.parent()?.join(resolved_gitdir)
        };
        let head = resolved_gitdir.join("HEAD");
        return head.is_file().then_some(head);
    }

    None
}

fn build_startup_welcome_message(config: &Config, available_models: &[ModelEntry]) -> String {
    if config.quiet_startup.unwrap_or(false) {
        return String::new();
    }

    let welcome = crate::overlay_system::WelcomeScreen::default();
    let mut message = format!("  {}\n", welcome.greeting);
    message.push_str("  Type a message to begin, or /help for commands.\n");

    if available_models
        .iter()
        .any(crate::models::model_requires_configured_credential)
    {
        let auth_path = Config::auth_path();
        if let Ok(auth) = crate::auth::AuthStorage::load(auth_path)
            && should_show_startup_oauth_hint(&auth)
        {
            message.push('\n');
            message.push_str(&format_startup_oauth_hint(&auth));
        }
    }

    message
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StartupChangelog {
    Condensed { latest_version: String },
    Full { markdown: String },
}

fn changelog_heading_matches_version(heading: &str, version: &str) -> bool {
    let token = heading
        .trim_start_matches('#')
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(|ch| matches!(ch, '[' | ']' | '(' | ')'));

    token == version || token == format!("v{version}")
}

fn collect_startup_changelog_sections(
    changelog: &str,
    current_version: &str,
    last_seen_version: &str,
) -> Option<String> {
    let mut sections = Vec::new();
    let mut current_section = Vec::new();
    let mut collecting = false;
    let mut saw_current_version = false;

    for line in changelog.lines() {
        if line.starts_with("## ") {
            if collecting && !current_section.is_empty() {
                sections.push(current_section.join("\n"));
                current_section.clear();
            }

            if changelog_heading_matches_version(line, last_seen_version) {
                break;
            }

            collecting =
                saw_current_version || changelog_heading_matches_version(line, current_version);
            if collecting {
                saw_current_version = true;
                current_section.push(line.to_string());
            }
            continue;
        }

        if collecting {
            current_section.push(line.to_string());
        }
    }

    if collecting && !current_section.is_empty() {
        sections.push(current_section.join("\n"));
    }

    let combined = sections.join("\n\n");
    let trimmed = combined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn persist_last_changelog_version_with_roots(
    global_dir: &Path,
    cwd: &Path,
    config_override: Option<&Path>,
    version: &str,
) -> crate::error::Result<PathBuf> {
    let patch = json!({ "lastChangelogVersion": version });
    if let Some(path) = config_override {
        return Config::patch_settings_to_path(path, patch);
    }

    Config::patch_settings_with_roots(SettingsScope::Global, global_dir, cwd, patch)
}

#[allow(clippy::too_many_arguments)]
fn prepare_startup_changelog_with_roots<'a>(
    config: &mut Config,
    global_dir: &Path,
    cwd: &Path,
    config_override: Option<&Path>,
    has_existing_messages: bool,
    persist_version_updates: bool,
    current_version: &str,
    changelog_markdown: impl FnOnce() -> &'a str,
) -> Option<StartupChangelog> {
    if has_existing_messages {
        return None;
    }

    let remember_version = |config: &mut Config| {
        if persist_version_updates
            && let Err(err) = persist_last_changelog_version_with_roots(
                global_dir,
                cwd,
                config_override,
                current_version,
            )
        {
            tracing::warn!("Failed to persist last changelog version: {err}");
        }
        config.last_changelog_version = Some(current_version.to_string());
    };

    let Some(last_seen_version) = config.last_changelog_version.as_deref() else {
        remember_version(config);
        return None;
    };

    if last_seen_version == current_version {
        return None;
    }

    let markdown = collect_startup_changelog_sections(
        changelog_markdown(),
        current_version,
        last_seen_version,
    )?;
    remember_version(config);

    if config.quiet_startup.unwrap_or(false) || config.collapse_changelog.unwrap_or(false) {
        Some(StartupChangelog::Condensed {
            latest_version: current_version.to_string(),
        })
    } else {
        Some(StartupChangelog::Full { markdown })
    }
}

#[cfg(test)]
mod startup_changelog_tests {
    use super::*;

    const SAMPLE_CHANGELOG: &str = r"# Changelog

## [Unreleased] (after v0.1.9)

- preview-only note

## [v0.1.9] -- 2026-03-12 -- Release

- shipped fix

## [v0.1.8] -- 2026-03-01 -- Release

- previous release
";

    fn tempdir() -> tempfile::TempDir {
        std::fs::create_dir_all(std::env::temp_dir()).expect("create temp root");
        tempfile::tempdir().expect("temp dir")
    }

    #[test]
    fn collect_startup_changelog_sections_starts_at_current_release() {
        let markdown =
            collect_startup_changelog_sections(SAMPLE_CHANGELOG, "0.1.9", "0.1.8").unwrap();

        assert!(markdown.contains("## [v0.1.9]"));
        assert!(markdown.contains("shipped fix"));
        assert!(!markdown.contains("Unreleased"));
        assert!(!markdown.contains("preview-only note"));
        assert!(!markdown.contains("v0.1.8"));
    }

    #[test]
    fn prepare_startup_changelog_with_roots_skips_unreleased_section() {
        let temp = tempdir();
        let config_path = temp.path().join("settings.json");
        let global_dir = temp.path().join("global");
        let cwd = temp.path().join("cwd");
        std::fs::create_dir_all(&global_dir).expect("global dir");
        std::fs::create_dir_all(&cwd).expect("cwd dir");

        let mut config = Config {
            last_changelog_version: Some("0.1.8".to_string()),
            ..Config::default()
        };

        let result = prepare_startup_changelog_with_roots(
            &mut config,
            &global_dir,
            &cwd,
            Some(&config_path),
            false,
            true,
            "0.1.9",
            || SAMPLE_CHANGELOG,
        );

        let markdown = match result {
            Some(StartupChangelog::Full { markdown }) => markdown,
            other => {
                assert!(
                    matches!(other, Some(StartupChangelog::Full { .. })),
                    "expected full startup changelog, got {other:?}"
                );
                return;
            }
        };
        assert!(markdown.contains("## [v0.1.9]"));
        assert!(!markdown.contains("Unreleased"));
        assert_eq!(config.last_changelog_version.as_deref(), Some("0.1.9"));

        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).expect("settings file"))
                .expect("valid settings json");
        assert_eq!(persisted["lastChangelogVersion"], "0.1.9");
    }

    #[test]
    fn prepare_startup_changelog_does_not_read_current_changelog() {
        let temp = tempdir();
        let global_dir = temp.path().join("global");
        let cwd = temp.path().join("cwd");
        std::fs::create_dir_all(&global_dir).expect("global dir");
        std::fs::create_dir_all(&cwd).expect("cwd dir");

        let mut config = Config {
            last_changelog_version: Some("0.1.9".to_string()),
            ..Config::default()
        };
        let read = std::cell::Cell::new(false);
        let result = prepare_startup_changelog_with_roots(
            &mut config,
            &global_dir,
            &cwd,
            None,
            false,
            false,
            "0.1.9",
            || {
                read.set(true);
                SAMPLE_CHANGELOG
            },
        );

        assert!(result.is_none());
        assert!(!read.get(), "current changelog should stay compressed");
    }
}

#[cfg(test)]
mod editor_keybinding_tests {
    use super::{AppAction, KeyBindings, TextArea, apply_editor_keybinding_overrides};

    fn keys_of(binding: &bubbles::key::Binding) -> Vec<String> {
        binding.get_keys().to_vec()
    }

    #[test]
    fn a_rebound_editor_action_reaches_the_editor() {
        // The failure this replaces: pi parsed the override, stored it,
        // matched it against the pressed key, and then handed the raw key to
        // a TextArea that had never heard of it.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("keybindings.json");
        std::fs::write(&path, r#"{ "deleteWordBackward": ["ctrl+q"] }"#).expect("write config");
        let keybindings = KeyBindings::load(&path).expect("load keybindings");

        let mut input = TextArea::new();
        let before = keys_of(&input.key_map.delete_word_backward);
        apply_editor_keybinding_overrides(&keybindings, &mut input);

        assert_eq!(
            keys_of(&input.key_map.delete_word_backward),
            vec!["ctrl+q".to_string()],
            "the override did not reach the editor (was {before:?})"
        );
    }

    #[test]
    fn an_untouched_action_keeps_every_key_the_editor_shipped() {
        // pi's catalog mirrors this widget's defaults but is not identical to
        // them — the widget also answers ctrl+h here — so overwriting entries
        // nobody asked about would silently remove working keys.
        let mut input = TextArea::new();
        let shipped = keys_of(&input.key_map.delete_character_backward);
        assert!(
            shipped.iter().any(|key| key == "ctrl+h"),
            "test premise changed: the widget no longer ships ctrl+h ({shipped:?})"
        );

        apply_editor_keybinding_overrides(&KeyBindings::new(), &mut input);
        assert_eq!(
            keys_of(&input.key_map.delete_character_backward),
            shipped,
            "defaults must pass through untouched"
        );
    }

    #[test]
    fn application_actions_are_not_pushed_into_the_editor() {
        // Submit belongs to pi's dispatcher; handing it to the editor would
        // make enter insert a newline instead of sending the message.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("keybindings.json");
        std::fs::write(&path, r#"{ "submit": ["ctrl+j"] }"#).expect("write config");
        let keybindings = KeyBindings::load(&path).expect("load keybindings");
        assert_eq!(
            keybindings.get_bindings(AppAction::Submit),
            KeyBindings::load(&path)
                .expect("reload")
                .get_bindings(AppAction::Submit),
            "premise: the override loaded"
        );

        let mut input = TextArea::new();
        let shipped = keys_of(&input.key_map.insert_newline);
        apply_editor_keybinding_overrides(&keybindings, &mut input);
        assert_eq!(
            keys_of(&input.key_map.insert_newline),
            shipped,
            "Submit must not reach the editor's newline entry"
        );
    }
}

/// The `TextArea` keymap entry an editor action drives, if it drives one.
///
/// `None` for everything pi's own dispatcher owns (Submit, Interrupt, the
/// pickers) and for the editor actions the widget has no entry for: `Yank`,
/// `YankPop` and `Undo`.
const fn editor_keymap_entry(
    key_map: &mut bubbles::textarea::KeyMap,
    action: AppAction,
) -> Option<&mut bubbles::key::Binding> {
    Some(match action {
        AppAction::CursorLeft => &mut key_map.character_backward,
        AppAction::CursorRight => &mut key_map.character_forward,
        AppAction::CursorWordLeft => &mut key_map.word_backward,
        AppAction::CursorWordRight => &mut key_map.word_forward,
        AppAction::CursorLineStart => &mut key_map.line_start,
        AppAction::CursorLineEnd => &mut key_map.line_end,
        AppAction::CursorUp => &mut key_map.line_previous,
        AppAction::CursorDown => &mut key_map.line_next,
        AppAction::JumpBackward => &mut key_map.input_begin,
        AppAction::JumpForward => &mut key_map.input_end,
        AppAction::DeleteCharBackward => &mut key_map.delete_character_backward,
        AppAction::DeleteCharForward => &mut key_map.delete_character_forward,
        AppAction::DeleteWordBackward => &mut key_map.delete_word_backward,
        AppAction::DeleteWordForward => &mut key_map.delete_word_forward,
        AppAction::DeleteToLineStart => &mut key_map.delete_before_cursor,
        AppAction::DeleteToLineEnd => &mut key_map.delete_after_cursor,
        AppAction::NewLine => &mut key_map.insert_newline,
        _ => return None,
    })
}

/// Teach the editor the editor keys the user rebound.
///
/// `keybindings.json` accepts all 59 actions, and for the editor-native ones
/// pi stored the override, matched it against the pressed key, and then
/// forwarded the raw key to a `TextArea` that had never heard of it. So
/// rebinding `deleteWordBackward` — the example in `load_from_user_config`'s
/// own documentation — did nothing at all.
///
/// Only overridden actions are pushed. pi's defaults were written to mirror
/// this widget's, but not exactly: the widget also answers `ctrl+h` for
/// delete-character-backward and `ctrl+home`/`ctrl+end` for the document
/// jumps, which pi's catalog does not list. Replacing untouched entries would
/// quietly take those away, so untouched entries are left alone and only a
/// deliberate override moves anything.
fn apply_editor_keybinding_overrides(keybindings: &KeyBindings, input: &mut TextArea) {
    let defaults = KeyBindings::new();
    for &action in AppAction::all() {
        let bound = keybindings.get_bindings(action);
        if bound.is_empty() || bound == defaults.get_bindings(action) {
            continue;
        }
        let Some(entry) = editor_keymap_entry(&mut input.key_map, action) else {
            continue;
        };
        let rendered: Vec<String> = bound.iter().map(ToString::to_string).collect();
        let keys: Vec<&str> = rendered.iter().map(String::as_str).collect();
        entry.set_keys(&keys);
    }
}

#[derive(Clone)]
struct PendingCredentialSync {
    id: String,
    provider: String,
    auth_path: PathBuf,
    origin: crate::extensions::SessionActionOrigin,
    status_prefix: String,
}

#[derive(Clone)]
struct ManualModelSelection {
    id: String,
    owner_session_id: String,
    origin: crate::extensions::SessionActionOrigin,
    previous: ModelEntry,
    selected: ModelEntry,
    thinking_only: Option<ThinkingLevel>,
    source: String,
    status_prefix: Option<String>,
}

struct PlanCommandRequest {
    id: String,
    owner_session_id: String,
    origin: crate::extensions::SessionActionOrigin,
}

/// The classic UI's live agent and its durable Session have one owner.
///
/// Idle editor operations access the Agent through this owner; complete user
/// turns use its SDK handle so persistence, retry and failover share the same
/// admission authority and state for the lifetime of the UI.
pub struct InteractiveAgent {
    handle: crate::sdk::AgentSessionHandle,
    plans: plan_commands::PlanController,
}

impl InteractiveAgent {
    async fn execute_plan_command(&mut self, args: &str) -> crate::error::Result<String> {
        self.plans.execute(&mut self.handle, args).await
    }

    /// Called only after a new, loaded, or durably forked Session and its
    /// matching transcript have been installed together under both locks.
    fn session_was_replaced(&mut self, plan_mode: crate::plan::PlanMode) {
        self.plans.clear_review();
        self.plans.forget_model_restore();
        self.handle.session_mut().invalidate_background_compaction();
        self.handle
            .session_mut()
            .agent
            .reset_session_scoped_state(plan_mode);
        self.handle
            .session()
            .refresh_extension_completion_host_state();
        self.handle.session().provider_admission_gate().clear();
    }
}

impl std::ops::Deref for InteractiveAgent {
    type Target = Agent;

    fn deref(&self) -> &Self::Target {
        &self.handle.session().agent
    }
}

impl std::ops::DerefMut for InteractiveAgent {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.handle.session_mut().agent
    }
}

/// The main interactive TUI application model.
#[allow(clippy::struct_excessive_bools)]
#[derive(bubbletea::Model)]
pub struct PiApp {
    // Multi-root workspace state (bd-cv653.3.12); installed post-construction.
    workspace: WorkspaceHandle,
    input: TextArea,
    fork_draft: Option<ForkDraft>,
    parked_fork_drafts: VecDeque<ForkDraft>,
    returned_fork_inputs: Arc<StdMutex<VecDeque<ReturnedForkInput>>>,
    active_fork_submission: Option<uuid::Uuid>,
    history: HistoryList,
    input_mode: InputMode,
    pending_inputs: VecDeque<PendingInput>,
    pending_inputs_paused_by_time_cap: bool,
    pending_inputs_paused_by_model_selection: bool,
    pending_inputs_paused_by_plan_control: bool,
    message_queue: Arc<StdMutex<InteractiveMessageQueue>>,
    injected_queue: Arc<StdMutex<InjectedMessageQueue>>,

    // Display state - viewport for scrollable conversation
    pub conversation_viewport: Viewport,
    /// When true, the viewport auto-scrolls to the bottom on new content.
    /// Set to false when the user manually scrolls up; re-enabled when they
    /// scroll back to the bottom or a new user message is submitted.
    follow_stream_tail: bool,
    /// Last thinking level successfully read from the session header for the
    /// input-frame badge. The render path uses `try_lock`, and falling back
    /// to the config default whenever the agent holds the session lock made
    /// the badge flicker between the session's real level and the default
    /// mid-turn (issue #197). `Cell` because the render path takes `&self`.
    thinking_badge_cache: std::cell::Cell<Option<ThinkingLevel>>,
    /// `/btw` side-question client on the smol role (bd-cv653.3.16);
    /// `None` when the role does not resolve or lacks credentials.
    btw_client: Option<Arc<pi::btw::BtwClient>>,
    /// Rebinds the `/btw` client when `/model smol <spec>` changes the role
    /// (bd-9jgrt); absent on surfaces without startup auth context.
    btw_factory: Option<pi::btw::BtwClientFactory>,
    spinner: SpinnerModel,
    agent_state: AgentState,
    program_status: ProgramStatus,
    program_resume: ProgramResume,

    // Terminal dimensions
    term_width: usize,
    term_height: usize,
    editor_padding_x: usize,

    // Conversation state
    messages: Vec<ConversationMessage>,
    current_response: String,
    current_thinking: String,
    current_assistant_start: (usize, usize),
    discard_incomplete_on_next_assistant: bool,
    thinking_visible: bool,
    tools_expanded: bool,
    current_tool: Option<String>,
    /// One-line invocation summary for the running tool, keyed by tool_id so
    /// interleaved (parallel) tool events can never stamp one tool's command
    /// onto another tool's output block. Shown in the status row and
    /// transcript header. Tuple is `(tool_id, summary)`.
    /// Invocation summaries keyed by tool_id: parallel batches emit ALL
    /// ToolStart/ToolInvocation events up front, so a single slot kept only
    /// the last tool's summary and every other header lost its command line.
    current_tool_summary: std::collections::HashMap<String, String>,
    /// tool_id of the most recent ToolStart — the status row shows that
    /// tool's invocation summary.
    current_tool_id: Option<String>,
    tool_progress: Option<ToolProgress>,
    pending_tool_output: Option<String>,
    /// Compact `todo_list.v1` footer summary (bd-cv653.3.9), state-driven
    /// from the todo tool's result details.
    todo_summary: Option<String>,

    // Session and config
    session: Arc<Mutex<Session>>,
    /// Shared generation source for extension Session actions. Advanced exactly
    /// when a new/resume/fork replacement commits so stale JS continuations
    /// cannot mutate the replacement Session.
    session_action_admission: SessionActionAdmissionGate,
    /// Session whose state is currently rendered by this `PiApp`. This is UI
    /// transition bookkeeping only; security-sensitive event ownership still
    /// verifies the authoritative Session mutex and fails closed on contention.
    displayed_session_id: Option<String>,
    config: Config,
    theme: Theme,
    styles: TuiStyles,
    markdown_style: GlamourStyleConfig,
    resources: ResourceLoader,
    resource_cli: ResourceCliOptions,
    /// Startup-configured package resolver retained for `/reload`. Direct
    /// `PiApp::new` construction starts fail-closed until its host installs an
    /// explicitly trusted manager.
    package_manager: PackageManager,
    /// Admission for project configuration reread by the retained resolver.
    workspace_trust_guard: Option<crate::workspace_trust::WorkspaceTrustGuard>,
    cwd: PathBuf,
    model_entry: ModelEntry,
    model_entry_shared: Arc<StdMutex<ModelEntry>>,
    model_scope: Vec<ModelEntry>,
    available_models: Vec<ModelEntry>,
    /// Snapshot of the route-only fallback registry synthesized by
    /// `PiApp::new_with_agent_session` when the caller supplied no registry and
    /// an explicitly empty `available_models` list. While the live snapshot is
    /// still this exact `Arc`, `refresh_runtime_model_choices` keeps
    /// `available_models` empty instead of leaking the synthetic fallback entry
    /// into model pickers; any subsequent `/login`, `set_model_registry`, or
    /// extension registration replaces the `Arc` and activates live discovery.
    synthetic_empty_model_registry: Option<Arc<crate::models::ModelRegistry>>,
    model: String,
    agent: Arc<Mutex<InteractiveAgent>>,
    save_enabled: bool,
    abort_handle: Option<AbortHandle>,
    goal_invocation: Option<GoalInvocation>,
    review_request_id: Option<String>,
    plan_request: Option<PlanCommandRequest>,
    model_selection: Option<ManualModelSelection>,
    pending_credential_sync: Option<PendingCredentialSync>,
    handoff_request_id: Option<String>,
    mcp_auth_request_id: Option<String>,
    bash_running: bool,

    // Token tracking
    total_usage: Usage,

    // Async channel for agent events
    event_tx: mpsc::Sender<PiMsg>,
    runtime_handle: RuntimeHandle,

    // Extension session state
    extension_streaming: Arc<AtomicBool>,
    extension_compacting: Arc<AtomicBool>,
    extension_ui_queue: VecDeque<ExtensionUiRequest>,
    active_extension_ui: Option<ExtensionUiRequest>,
    active_extension_ui_navigation: Option<ActiveExtensionNavigation>,
    /// Ask-tool picker state (bd-cv653.3.8): the shared tool handle for
    /// answering, queued requests, and the in-flight card.
    ask_tool: Option<crate::ask::AskTool>,
    ask_ui_queue: VecDeque<crate::ask::AskUiRequest>,
    active_ask_ui: Option<ActiveAskCard>,
    /// bd-1qol9: globally ordered, mutually exclusive input-card state.
    /// One of {Ask, Extension} matches whichever slot above holds a card.
    active_input_card_kind: Option<InputCardKind>,
    /// Global arrival order across BOTH card kinds; activation pops the head
    /// once its slot frees up.
    input_card_order: VecDeque<InputCardKind>,
    /// Draft captured on FIRST card activation of a turn and restored after
    /// the final card resolves (explicit merge: only into an empty editor).
    card_draft_snapshot: Option<String>,
    extension_custom_overlay: Option<ExtensionCustomOverlay>,
    extension_custom_active: bool,
    extension_custom_key_queue: VecDeque<String>,

    // Status message (for slash command feedback)
    status_message: Option<String>,

    // Login flow state (awaiting sensitive credential input)
    pending_oauth: Option<PendingOAuth>,
    login_attempt: Option<LoginAttempt>,

    // Extension system
    extensions: Option<ExtensionManager>,

    // MCP client registry (bd-cv653.6.1); None when bootstrap failed.
    mcp_manager: Option<std::sync::Arc<crate::mcp::McpManager>>,

    // Keybindings for action dispatch
    keybindings: crate::keybindings::KeyBindings,

    /// Session-scoped per-role model overrides set via `/model <role> <spec>`
    /// (bd-cv653.3.1). Values are `(provider, model_id)`. Consumed by
    /// role-aware features (advisor, plan mode, titling) as they land.
    role_model_overrides: std::collections::HashMap<crate::models::ModelRole, (String, String)>,

    /// Bounded, authenticated tiny/smol completion for automatic naming.
    title_client: Option<Arc<crate::session_title::TitleClient>>,
    /// Guard so titling fires at most once per session.
    title_requested: bool,
    /// Dropping the UI or replacing its session cancels provider work.
    title_cancellation: Option<crate::session_title::TitleCancellation>,
    /// Do not repeat a failed optional refresh for the same saved prompt.
    title_refresh_attempted: Option<(String, String)>,

    // Track last Ctrl+C time for double-tap quit detection
    last_ctrlc_time: Option<std::time::Instant>,
    // Track last Escape time for double-tap tree/fork
    last_escape_time: Option<std::time::Instant>,

    // Autocomplete state
    autocomplete: AutocompleteState,

    // Session picker overlay for /resume
    session_picker: Option<SessionPickerOverlay>,

    // Settings UI overlay for /settings
    settings_ui: Option<SettingsUiState>,

    // Theme picker overlay
    theme_picker: Option<ThemePickerOverlay>,

    // Tree navigation UI state (for /tree command)
    tree_ui: Option<TreeUiState>,

    // Capability prompt overlay (extension permission request)
    capability_prompt: Option<CapabilityPromptOverlay>,

    /// Ordered FIFO of capability prompts waiting for the active overlay
    /// to resolve (bd-yllbn). Bounded by MAX_CAPABILITY_PROMPT_QUEUE.
    capability_prompt_queue: VecDeque<CapabilityPromptOverlay>,
    /// Monotonic counter assigning one generation per capability request.
    capability_prompt_generation: u64,

    // Branch picker overlay (Ctrl+B quick branch switching)
    branch_picker: Option<BranchPickerOverlay>,

    // Model selector overlay (Ctrl+L)
    model_selector: Option<crate::model_selector::ModelSelectorOverlay>,

    // Frame timing telemetry (PERF-3)
    frame_timing: FrameTimingStats,
    tui_pressure_frame_p99_us: Arc<AtomicU64>,

    // Memory pressure monitoring (PERF-6)
    memory_monitor: MemoryMonitor,

    // Per-message render cache (PERF-1)
    message_render_cache: MessageRenderCache,

    // Pre-allocated reusable buffers for view() hot path (PERF-7)
    render_buffers: RenderBuffers,

    // Current VCS info for the status bar (refreshed on startup + after
    // each agent turn). Shows `jj:<change_id> <description>` in jj repos
    // and the git branch name otherwise.
    vcs_info: Option<String>,
    // Startup banner shown in an empty conversation.
    startup_welcome: String,
    // Startup changelog notice shown for first launch after an upgrade.
    startup_changelog: Option<StartupChangelog>,

    // RAII guard for tmux wheel scroll override (dropped on exit/panic).
    #[allow(dead_code)]
    tmux_wheel_guard: Option<TmuxWheelGuard>,
}

impl BubbleteaModel for Box<PiApp> {
    fn init(&self) -> Option<Cmd> {
        self.as_ref().init()
    }

    fn update(&mut self, msg: Message) -> Option<Cmd> {
        self.as_mut().update(msg)
    }

    fn view(&self) -> String {
        self.as_ref().view()
    }
}

impl PiApp {
    /// Install the startup-configured resolver used by `/reload`.
    ///
    /// Keeping this as one explicit seam prevents reload from reconstructing a
    /// resolver whose default trust differs from the decision made at startup.
    pub(crate) fn set_reload_package_manager(
        &mut self,
        package_manager: PackageManager,
        workspace_trust_guard: Option<crate::workspace_trust::WorkspaceTrustGuard>,
    ) {
        self.package_manager = match &workspace_trust_guard {
            Some(guard) => package_manager.with_project_trust(guard.trusted()),
            None => package_manager,
        };
        self.workspace_trust_guard = workspace_trust_guard;
    }

    /// Attach the session workspace root handle (bd-cv653.3.12). Installed
    /// after construction by hosts that own the shared root set.
    pub fn set_workspace(&mut self, workspace: WorkspaceHandle) {
        self.autocomplete.set_workspace(workspace.clone());
        self.workspace = workspace;
    }
    /// Live workspace root handle for @-file processing and /add-dir.
    pub const fn workspace(&self) -> &WorkspaceHandle {
        &self.workspace
    }

    /// Attach the `/btw` side-question client (bd-cv653.3.16).
    pub fn set_btw_client(&mut self, client: Arc<pi::btw::BtwClient>) {
        self.btw_client = Some(client);
    }

    /// Install the factory used to rebind the `/btw` client on smol-role
    /// change (bd-9jgrt).
    pub fn set_btw_factory(&mut self, factory: pi::btw::BtwClientFactory) {
        self.btw_factory = Some(factory);
    }

    /// Rebuild the `/btw` side-question client for `entry` (bd-9jgrt).
    /// Returns `None` when no factory is installed (rebind unsupported on
    /// this surface); `Some(true)` when rebound; `Some(false)` when the
    /// factory could not serve the entry (previous binding kept).
    fn rebuild_btw_client(&mut self, entry: &crate::models::ModelEntry) -> Option<bool> {
        let client = (self.btw_factory.as_ref()?)(entry)?;
        self.btw_client = Some(client);
        Some(true)
    }
    fn initial_window_size_cmd() -> Cmd {
        Cmd::new(|| {
            let (width, height) = terminal::size().unwrap_or((80, 24));
            Message::new(WindowSizeMsg { width, height })
        })
    }

    fn autocomplete_refresh_cmd() -> Option<Cmd> {
        if std::env::var_os("PI_TEST_MODE").is_some() {
            return None;
        }
        Some(Cmd::new(|| {
            std::thread::sleep(std::time::Duration::from_secs(30));
            Message::new(PiMsg::AutocompleteRefresh)
        }))
    }

    fn startup_init_cmd(input_cmd: Option<Cmd>, pending_cmd: Option<Cmd>) -> Option<Cmd> {
        let startup_cmd = sequence(vec![Some(Self::initial_window_size_cmd()), pending_cmd]);
        batch(vec![
            input_cmd,
            startup_cmd,
            Self::autocomplete_refresh_cmd(),
        ])
    }

    /// Create a new Pi application.
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_lines)]
    pub fn new(
        agent: Agent,
        session: Arc<Mutex<Session>>,
        config: Config,
        resources: ResourceLoader,
        resource_cli: ResourceCliOptions,
        cwd: PathBuf,
        model_entry: ModelEntry,
        model_scope: Vec<ModelEntry>,
        available_models: Vec<ModelEntry>,
        title_client: Option<Arc<crate::session_title::TitleClient>>,
        pending_inputs: Vec<PendingInput>,
        event_tx: mpsc::Sender<PiMsg>,
        runtime_handle: RuntimeHandle,
        save_enabled: bool,
        persist_startup_settings: bool,
        extensions: Option<ExtensionManager>,
        keybindings_override: Option<KeyBindings>,
        messages: Vec<ConversationMessage>,
        total_usage: Usage,
        mcp_manager: Option<std::sync::Arc<crate::mcp::McpManager>>,
    ) -> Self {
        let mut agent_session = AgentSession::new(
            agent,
            session,
            save_enabled,
            config.resolved_compaction_settings(model_entry.model.context_window),
        )
        .with_runtime_handle(runtime_handle.clone());
        agent_session.extensions = extensions.map(crate::extensions::ExtensionRegion::new);
        Self::from_agent_session(
            agent_session,
            config,
            resources,
            resource_cli,
            cwd,
            model_entry,
            model_scope,
            available_models,
            title_client,
            pending_inputs,
            event_tx,
            runtime_handle,
            save_enabled,
            persist_startup_settings,
            keybindings_override,
            messages,
            total_usage,
            mcp_manager,
            None,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn from_agent_session(
        mut agent_session: AgentSession,
        mut config: Config,
        resources: ResourceLoader,
        resource_cli: ResourceCliOptions,
        cwd: PathBuf,
        model_entry: ModelEntry,
        model_scope: Vec<ModelEntry>,
        available_models: Vec<ModelEntry>,
        title_client: Option<Arc<crate::session_title::TitleClient>>,
        pending_inputs: Vec<PendingInput>,
        event_tx: mpsc::Sender<PiMsg>,
        runtime_handle: RuntimeHandle,
        save_enabled: bool,
        persist_startup_settings: bool,
        keybindings_override: Option<KeyBindings>,
        messages: Vec<ConversationMessage>,
        total_usage: Usage,
        mcp_manager: Option<std::sync::Arc<crate::mcp::McpManager>>,
        failover: Option<crate::sdk::FailoverOptions>,
    ) -> Self {
        let session = Arc::clone(&agent_session.session);
        // Keep the authoritative routes, including unready models, and admit
        // entries supplied by embedders before extensions receive this catalog.
        let seeded_empty_catalog =
            agent_session.model_registry().is_none() && available_models.is_empty();
        let mut registry = agent_session.model_registry().cloned().unwrap_or_default();
        registry.merge_missing_entries(available_models.clone());
        registry.merge_missing_entries(vec![model_entry.clone()]);
        agent_session.set_model_registry(registry);
        let synthetic_empty_model_registry = if seeded_empty_catalog {
            agent_session.model_registry_snapshot().ok().flatten()
        } else {
            None
        };
        let extensions = agent_session
            .extensions
            .as_ref()
            .map(|region| region.manager().clone());
        let session_action_admission = agent_session.session_action_admission_gate();
        let provider_admission = agent_session.provider_admission_gate();
        let extension_model_catalog = agent_session.extension_model_catalog();
        if let Some(manager) = &mcp_manager {
            agent_session.set_mcp_manager(Arc::clone(manager));
        }
        // Get terminal size
        let (term_width, term_height) =
            terminal::size().map_or((80, 24), |(w, h)| (w as usize, h as usize));

        let theme = Theme::resolve(&config, &cwd);
        let styles = theme.tui_styles();
        let mut markdown_style = theme.glamour_style_config();
        markdown_style.code_block.block.margin = Some(config.markdown_code_block_indent() as usize);
        let editor_padding_x = config.editor_padding_x.unwrap_or(0).min(3) as usize;
        let autocomplete_max_visible =
            config.autocomplete_max_visible.unwrap_or(5).clamp(3, 20) as usize;
        let thinking_visible = !config.hide_thinking_block.unwrap_or(false);

        // Configure text area for input
        let mut input = TextArea::new();
        input.placeholder = "Type a message... (/help, /exit)".to_string();
        input.show_line_numbers = false;
        input.prompt = "> ".to_string();
        input.set_height(3); // Start with 3 lines
        input.set_width(term_width.saturating_sub(5 + editor_padding_x));
        input.max_height = 10; // Allow expansion up to 10 lines
        input.focus();

        let spinner = SpinnerModel::with_spinner(spinners::dot()).style(styles.accent.clone());

        // Configure viewport for conversation history.
        // Height budget at startup (idle):
        // header(4) + scroll-indicator reserve(1) + input_decoration(2) + input_lines + footer(2).
        let chrome = 4 + 1 + 2 + 2;
        let viewport_height = term_height.saturating_sub(chrome + input.height());
        let mut conversation_viewport =
            Viewport::new(term_width.saturating_sub(2), viewport_height);
        conversation_viewport.mouse_wheel_enabled = true;
        conversation_viewport.mouse_wheel_delta = 1;

        let model = format!(
            "{}/{}",
            model_entry.model.provider.as_str(),
            model_entry.model.id.as_str()
        );

        let model_entry_shared = Arc::new(StdMutex::new(model_entry.clone()));
        let extension_streaming = Arc::new(AtomicBool::new(false));
        let extension_compacting = Arc::new(AtomicBool::new(false));
        let steering_mode = parse_queue_mode_or_default(config.steering_mode.as_deref());
        let follow_up_mode = parse_queue_mode_or_default(config.follow_up_mode.as_deref());
        let message_queue = Arc::new(StdMutex::new(InteractiveMessageQueue::new(
            steering_mode,
            follow_up_mode,
        )));
        let injected_queue = Arc::new(StdMutex::new(InjectedMessageQueue::new(
            steering_mode,
            follow_up_mode,
        )));

        let agent = &mut agent_session.agent;
        agent.set_queue_modes(steering_mode, follow_up_mode);
        {
            let steering_queue = Arc::clone(&message_queue);
            let follow_up_queue = Arc::clone(&message_queue);
            let injected_steering_queue = Arc::clone(&injected_queue);
            let injected_follow_up_queue = Arc::clone(&injected_queue);
            let steering_fetcher = move || -> BoxFuture<'static, Vec<QueuedAgentMessage>> {
                let steering_queue = Arc::clone(&steering_queue);
                let injected_steering_queue = Arc::clone(&injected_steering_queue);
                Box::pin(async move {
                    let mut out = Vec::new();
                    if let Ok(mut queue) = steering_queue.lock() {
                        out.extend(queue.pop_steering());
                    }
                    if let Ok(mut queue) = injected_steering_queue.lock() {
                        out.extend(
                            queue
                                .pop_steering()
                                .into_iter()
                                .map(QueuedAgentMessage::generated),
                        );
                    }
                    out
                })
            };
            let follow_up_fetcher = move || -> BoxFuture<'static, Vec<QueuedAgentMessage>> {
                let follow_up_queue = Arc::clone(&follow_up_queue);
                let injected_follow_up_queue = Arc::clone(&injected_follow_up_queue);
                Box::pin(async move {
                    let mut out = Vec::new();
                    if let Ok(mut queue) = follow_up_queue.lock() {
                        out.extend(queue.pop_follow_up());
                    }
                    if let Ok(mut queue) = injected_follow_up_queue.lock() {
                        out.extend(
                            queue
                                .pop_follow_up()
                                .into_iter()
                                .map(QueuedAgentMessage::generated),
                        );
                    }
                    out
                })
            };
            agent.register_message_fetchers(
                Some(Arc::new(steering_fetcher)),
                Some(Arc::new(follow_up_fetcher)),
            );
        }
        let keybindings = keybindings_override.unwrap_or_else(|| {
            // Load keybindings from user config (with defaults as fallback).
            let keybindings_result = KeyBindings::load_from_user_config();
            if keybindings_result.has_warnings() {
                tracing::warn!(
                    target: crate::config::USER_DIAGNOSTIC_TARGET,
                    "Keybindings warnings: {}",
                    keybindings_result.format_warnings()
                );
            }
            keybindings_result.bindings
        });
        // The editor owns its own key handling, so an override of an
        // editor-native action only takes effect if it is handed over.
        apply_editor_keybinding_overrides(&keybindings, &mut input);

        // Initialize autocomplete with catalog from resources
        let mut autocomplete_catalog = AutocompleteCatalog::from_resources(&resources);
        if let Some(manager) = &extensions {
            autocomplete_catalog.extension_commands = extension_commands_for_catalog(manager);
        }
        let mut autocomplete = AutocompleteState::new(cwd.clone(), autocomplete_catalog);
        autocomplete.max_visible = autocomplete_max_visible;
        if std::env::var_os("PI_TEST_MODE").is_none() {
            autocomplete.provider.refresh_background();
        }

        let vcs_info = read_vcs_info(&cwd);
        let startup_welcome = build_startup_welcome_message(&config, &available_models);
        let config_override = Config::config_path_override_from_env(&cwd);
        let startup_changelog = prepare_startup_changelog_with_roots(
            &mut config,
            &Config::global_dir(),
            &cwd,
            config_override.as_deref(),
            !messages.is_empty(),
            persist_startup_settings,
            VERSION,
            crate::embedded_assets::changelog,
        );

        let displayed_session_id = session
            .try_lock()
            .ok()
            .map(|session| session.header.id.clone());
        // A resumed conversation already has an established topic. Automatic
        // naming is admitted only for a new session's first exchange.
        let title_requested = !agent_session.agent.messages().is_empty();
        let agent = InteractiveAgent {
            handle: crate::sdk::AgentSessionHandle::from_session_with_listeners(
                agent_session,
                crate::sdk::EventListeners::default(),
            )
            .with_retry(crate::failover::RetryPolicy::from_config(&config))
            .with_failover(failover),
            plans: plan_commands::PlanController::new(None).with_provider_policy(
                config.disabled_providers.clone().unwrap_or_default(),
                config.model_scope_overrides.clone().unwrap_or_default(),
            ),
        };
        let mut app = Self {
            input,
            fork_draft: None,
            parked_fork_drafts: VecDeque::new(),
            returned_fork_inputs: Arc::default(),
            active_fork_submission: None,
            workspace: WorkspaceHandle::default(),
            history: HistoryList::new(),
            input_mode: InputMode::SingleLine,
            pending_inputs: VecDeque::from(pending_inputs),
            pending_inputs_paused_by_time_cap: false,
            pending_inputs_paused_by_model_selection: false,
            pending_inputs_paused_by_plan_control: false,
            message_queue,
            injected_queue: Arc::clone(&injected_queue),
            conversation_viewport,
            follow_stream_tail: true,
            thinking_badge_cache: std::cell::Cell::new(None),
            btw_client: None,
            btw_factory: None,
            spinner,
            agent_state: AgentState::Idle,
            program_status: ProgramStatus::default(),
            program_resume: ProgramResume::default(),
            term_width,
            term_height,
            editor_padding_x,
            messages,
            current_response: String::new(),
            current_thinking: String::new(),
            current_assistant_start: (0, 0),
            discard_incomplete_on_next_assistant: false,
            thinking_visible,
            tools_expanded: true,
            current_tool: None,
            current_tool_summary: std::collections::HashMap::new(),
            current_tool_id: None,
            tool_progress: None,
            pending_tool_output: None,
            todo_summary: None,
            session,
            session_action_admission,
            displayed_session_id,
            config,
            theme,
            styles,
            markdown_style,
            resources,
            resource_cli,
            package_manager: PackageManager::new(cwd.clone()).with_project_trust(false),
            workspace_trust_guard: None,
            cwd,
            model_entry,
            model_entry_shared: model_entry_shared.clone(),
            model_scope,
            available_models,
            synthetic_empty_model_registry,
            model,
            agent: Arc::new(Mutex::new(agent)),
            total_usage,
            event_tx,
            runtime_handle,
            extension_streaming: extension_streaming.clone(),
            extension_compacting: extension_compacting.clone(),
            extension_ui_queue: VecDeque::new(),
            active_extension_ui: None,
            active_extension_ui_navigation: None,
            ask_tool: None,
            ask_ui_queue: VecDeque::new(),
            active_ask_ui: None,
            active_input_card_kind: None,
            input_card_order: VecDeque::new(),
            card_draft_snapshot: None,
            extension_custom_overlay: None,
            extension_custom_active: false,
            extension_custom_key_queue: VecDeque::new(),
            status_message: None,
            save_enabled,
            abort_handle: None,
            goal_invocation: None,
            review_request_id: None,
            plan_request: None,
            model_selection: None,
            pending_credential_sync: None,
            handoff_request_id: None,
            mcp_auth_request_id: None,
            bash_running: false,
            pending_oauth: None,
            login_attempt: None,
            extensions,
            mcp_manager,
            keybindings,
            role_model_overrides: std::collections::HashMap::new(),
            title_client,
            title_requested,
            title_cancellation: None,
            title_refresh_attempted: None,
            last_ctrlc_time: None,
            last_escape_time: None,
            autocomplete,
            session_picker: None,
            settings_ui: None,
            theme_picker: None,
            tree_ui: None,
            capability_prompt: None,
            capability_prompt_queue: VecDeque::new(),
            capability_prompt_generation: 0,
            branch_picker: None,
            model_selector: None,
            frame_timing: FrameTimingStats::new(),
            tui_pressure_frame_p99_us: Arc::new(AtomicU64::new(0)),
            memory_monitor: MemoryMonitor::new_default(),
            message_render_cache: MessageRenderCache::new(),
            render_buffers: RenderBuffers::new(),
            vcs_info,
            startup_welcome,
            startup_changelog,
            tmux_wheel_guard: TmuxWheelGuard::install(),
        };

        if let Some(manager) = app.extensions.clone() {
            manager.set_session_action_origin_source(app.session_action_admission.origin_source());
            let session_handle = Arc::new(InteractiveExtensionSession {
                session: Arc::clone(&app.session),
                model_entry: model_entry_shared,
                model_catalog: extension_model_catalog,
                is_streaming: extension_streaming,
                is_compacting: extension_compacting,
                config: app.config.clone(),
                save_enabled: app.save_enabled,
                provider_admission,
                session_action_admission: app.session_action_admission.clone(),
            });
            manager.set_session(session_handle);

            manager.set_host_actions(Arc::new(InteractiveExtensionHostActions {
                session: Arc::clone(&app.session),
                agent: Arc::clone(&app.agent),
                event_tx: app.event_tx.clone(),
                extension_streaming: Arc::clone(&app.extension_streaming),
                user_queue: Arc::clone(&app.message_queue),
                injected_queue,
                session_action_admission: app.session_action_admission.clone(),
            }));
        }

        app.scroll_to_bottom();

        // Version update check (non-blocking, cache-only on startup)
        if app.config.should_check_for_updates()
            && let crate::version_check::VersionCheckResult::UpdateAvailable { latest } =
                crate::version_check::check_cached()
        {
            app.status_message = Some(format!(
                "New version {latest} available (current: {})",
                crate::version_check::CURRENT_VERSION
            ));
        }

        app
    }

    #[must_use]
    pub fn session_handle(&self) -> Arc<Mutex<Session>> {
        Arc::clone(&self.session)
    }

    #[must_use]
    pub fn agent_handle(&self) -> Arc<Mutex<InteractiveAgent>> {
        Arc::clone(&self.agent)
    }

    /// Get the current status message (for testing).
    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_deref()
    }

    /// Snapshot the in-memory conversation buffer (integration test helper).
    pub fn conversation_messages_for_test(&self) -> &[ConversationMessage] {
        &self.messages
    }

    /// Return the memory summary string (integration test helper).
    pub fn memory_summary_for_test(&self) -> String {
        self.memory_monitor.summary()
    }

    /// Enable frame timing telemetry for integration tests without mutating
    /// process environment.
    pub const fn enable_frame_timing_for_test(&mut self) {
        self.frame_timing.enable_for_test();
    }

    /// Clear frame timing samples for the next integration-test surface.
    pub fn reset_frame_timing_for_test(&mut self) {
        self.frame_timing.reset_for_test();
    }

    /// Return a redaction-safe frame-budget snapshot for integration tests.
    pub fn frame_budget_snapshot_for_test(&self, surface: &str, fixture: &Value) -> Value {
        self.frame_timing.snapshot_json(surface, fixture)
    }

    /// Install a deterministic RSS sampler for integration tests.
    ///
    /// This replaces `/proc/self` RSS sampling with a caller-provided function
    /// and enables immediate sampling cadence (`sample_interval = 0`).
    pub fn install_memory_rss_reader_for_test(
        &mut self,
        read_fn: Box<dyn Fn() -> Option<usize> + Send>,
    ) {
        let mut monitor = MemoryMonitor::new_with_reader_fn(read_fn);
        monitor.sample_interval = std::time::Duration::ZERO;
        monitor.last_collapse = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(std::time::Instant::now);
        self.memory_monitor = monitor;
    }

    /// Force a memory monitor sample + action pass (integration test helper).
    pub fn force_memory_cycle_for_test(&mut self) {
        self.memory_monitor.maybe_sample();
        self.run_memory_pressure_actions();
    }

    /// Force progressive-collapse timing eligibility (integration test helper).
    pub fn force_memory_collapse_tick_for_test(&mut self) {
        self.memory_monitor.last_collapse = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(std::time::Instant::now);
    }

    /// Get a reference to the model selector overlay (for testing).
    pub const fn model_selector(&self) -> Option<&crate::model_selector::ModelSelectorOverlay> {
        self.model_selector.as_ref()
    }

    /// Check if the branch picker is currently open (for testing).
    pub const fn has_branch_picker(&self) -> bool {
        self.branch_picker.is_some()
    }

    /// Return whether the conversation prefix cache is currently valid for
    /// the current message count (integration test helper for PERF-2).
    pub const fn prefix_cache_valid_for_test(&self) -> bool {
        self.message_render_cache.prefix_valid(self.messages.len())
    }

    /// Return the length of the cached conversation prefix
    /// (integration test helper for PERF-2).
    pub fn prefix_cache_len_for_test(&self) -> usize {
        self.message_render_cache.prefix_get().len()
    }

    /// Return the current view capacity hint from render buffers
    /// (integration test helper for PERF-7).
    pub const fn render_buffer_capacity_hint_for_test(&self) -> usize {
        self.render_buffers.view_capacity_hint()
    }

    /// Initialize the application.
    fn init(&self) -> Option<Cmd> {
        // Deliberately do NOT start the text-input cursor blink loop. The
        // textarea's blink fires a `BlinkMsg` every ~530ms forever, and every
        // tick repaints the whole alternate-screen TUI — pure idle output churn
        // for terminal hosts (and wasted CPU/bandwidth over SSH). The cursor
        // still renders solid-on (a focused cursor's blink state starts "shown"
        // and we never toggle it), so input remains perfectly usable. Cursor
        // movement re-arms the blink via `blink_cmd()` inside TextArea::update,
        // so we also drop the blink messages defensively in `update_inner`.
        // Spinner ticks are started lazily when we transition idle -> busy.
        let input_cmd = None;
        let pending_cmd = if self.pending_inputs.is_empty() {
            None
        } else {
            Some(Cmd::new(|| Message::new(PiMsg::RunPending)))
        };
        // Ensure the initial window-size refresh lands before any queued startup work.
        Self::startup_init_cmd(input_cmd, pending_cmd)
    }

    fn spinner_init_cmd(&self) -> Option<Cmd> {
        if std::env::var_os("PI_TEST_MODE").is_some() {
            None
        } else {
            BubbleteaModel::init(&self.spinner)
        }
    }

    fn refresh_program_resume(&mut self) {
        let approval_mode = self.agent.try_lock().ok().map(|agent| {
            agent
                .approval_state()
                .as_ref()
                .map(crate::approval::ApprovalState::mode)
        });
        if let Some(mode) = approval_mode {
            self.program_resume.set_approval_mode(mode);
        }
        if let Ok(session) = self.session.try_lock() {
            let path = if self.save_enabled {
                session.persisted_resume_path()
            } else {
                None
            };
            self.program_resume
                .refresh(&session.header.id, path, &self.cwd);
        }
    }

    /// Handle messages (keyboard input, async events, etc.).
    #[allow(clippy::too_many_lines)]
    fn update(&mut self, msg: Message) -> Option<Cmd> {
        let update_start = if self.frame_timing.enabled {
            Some(std::time::Instant::now())
        } else {
            None
        };
        let was_busy = !matches!(self.agent_state, AgentState::Idle);
        let was_spinner_visible = self.spinner_visible();
        if msg.is::<KeyMsg>() {
            self.program_status.resting = TerminalStatus::Idle;
        }
        let result = self.update_inner(msg);
        self.apply_parked_fork_draft();
        let foreground = if self.capability_prompt.is_some() {
            Some(TerminalStatus::Permission)
        } else if self.pending_oauth.is_some()
            && self
                .login_attempt
                .as_ref()
                .is_none_or(|attempt| !attempt.submitting)
        {
            Some(TerminalStatus::Auth)
        } else {
            TerminalStatus::for_card(
                self.active_ask_ui
                    .as_ref()
                    .and_then(|card| card.request.request.questions.get(card.question_index)),
                self.active_extension_ui.as_ref(),
            )
            .or_else(|| {
                (!matches!(self.agent_state, AgentState::Idle)).then_some(TerminalStatus::Working)
            })
        };
        self.program_status.refresh(foreground);
        self.refresh_program_resume();
        let became_busy = !was_busy && !matches!(self.agent_state, AgentState::Idle);
        let spinner_became_visible = !was_spinner_visible && self.spinner_visible();
        let result = if became_busy || spinner_became_visible {
            batch(vec![result, self.spinner_init_cmd()])
        } else {
            result
        };
        if let Some(start) = update_start {
            self.frame_timing
                .record_update(micros_as_u64(start.elapsed().as_micros()));
        }
        result
    }

    /// Inner update handler (extracted for frame timing instrumentation).
    #[allow(clippy::too_many_lines)]
    fn update_inner(&mut self, msg: Message) -> Option<Cmd> {
        if self.prune_expired_ask_cards() && msg.is::<KeyMsg>() {
            // This key belonged to the cancelled card. In particular, Enter
            // must not submit the pre-card draft restored by pruning.
            return None;
        }
        // Memory pressure sampling + progressive collapse (PERF-6)
        self.memory_monitor.maybe_sample();
        self.run_memory_pressure_actions();

        // Handle our custom Pi messages (take ownership to avoid per-token clone).
        if msg.is::<PiMsg>() {
            let pi_msg = msg
                .downcast::<PiMsg>()
                .expect("PiMsg downcast should succeed after type check");
            return self.handle_pi_message(pi_msg);
        }

        if let Some(size) = msg.downcast_ref::<WindowSizeMsg>() {
            self.set_terminal_size(size.width as usize, size.height as usize);
            return None;
        }

        // Handle mouse wheel events: route to overlays when open, otherwise
        // scroll the conversation viewport.
        if let Some(mouse) = msg.downcast_ref::<MouseMsg>()
            && mouse.is_wheel()
            && (mouse.button == MouseButton::WheelUp || mouse.button == MouseButton::WheelDown)
        {
            let is_up = mouse.button == MouseButton::WheelUp;
            return self.handle_mouse_wheel(is_up);
        }

        // Ignore spinner ticks when no spinner row is visible so old tick
        // chains naturally stop and do not trigger hidden redraw churn.
        if msg.downcast_ref::<SpinnerTickMsg>().is_some() && !self.spinner_visible() {
            return None;
        }

        // Drop cursor-blink messages before they reach the textarea. We never
        // start the blink loop in `init()`, but TextArea::update re-arms it via
        // `blink_cmd()` on every cursor movement; swallowing the blink messages
        // here keeps that chain from ever sustaining, so the runtime can stay
        // idle (parked) between real events instead of repainting every ~530ms.
        // The cursor stays rendered solid-on, which is the desired behavior.
        if msg.downcast_ref::<InitialBlinkMsg>().is_some()
            || msg.downcast_ref::<CursorBlinkMsg>().is_some()
            || msg.downcast_ref::<BlinkCanceledMsg>().is_some()
        {
            return None;
        }

        // Handle keyboard input via keybindings layer
        if let Some(key) = msg.downcast_ref::<KeyMsg>() {
            // Clear status message on any key press
            self.status_message = None;
            if key.key_type != KeyType::Esc {
                self.last_escape_time = None;
            }

            if self.handle_custom_extension_key(key) {
                return None;
            }

            // /tree modal captures all input while active.
            if self.tree_ui.is_some() {
                return self.handle_tree_ui_key(key);
            }

            // Capability prompt modal captures all input while active.
            if self.capability_prompt.is_some() {
                return self.handle_capability_prompt_key(key);
            }

            // Branch picker modal captures all input while active.
            if self.branch_picker.is_some() {
                return self.handle_branch_picker_key(key);
            }

            // Model selector modal captures all input while active.
            if self.model_selector.is_some() {
                return self.handle_model_selector_key(key);
            }

            // Theme picker modal captures all input while active.
            if self.theme_picker.is_some() {
                let mut picker = self
                    .theme_picker
                    .take()
                    .expect("checked theme_picker is_some");
                match key.key_type {
                    KeyType::Up => picker.select_prev(),
                    KeyType::Down => picker.select_next(),
                    KeyType::PgUp => picker.select_page_up(),
                    KeyType::PgDown => picker.select_page_down(),
                    KeyType::Runes if key.runes == ['k'] => picker.select_prev(),
                    KeyType::Runes if key.runes == ['j'] => picker.select_next(),
                    KeyType::Enter => {
                        if let Some(item) = picker.selected_item() {
                            let loaded = match item {
                                ThemePickerItem::BuiltIn(name) => Ok(match *name {
                                    "light" => Theme::light(),
                                    "solarized" => Theme::solarized(),
                                    _ => Theme::dark(),
                                }),
                                ThemePickerItem::File { path, .. } => Theme::load(path),
                            };

                            match loaded {
                                Ok(theme) => {
                                    let theme_name = theme.name.clone();
                                    self.apply_theme(theme);
                                    self.config.theme = Some(theme_name.clone());
                                    if let Err(e) = self.persist_project_theme(&theme_name) {
                                        self.status_message =
                                            Some(format!("Failed to persist theme: {e}"));
                                    } else {
                                        self.status_message =
                                            Some(format!("Switched to theme: {theme_name}"));
                                    }
                                }
                                Err(e) => {
                                    self.status_message =
                                        Some(format!("Failed to load selected theme: {e}"));
                                }
                            }
                        }
                        self.theme_picker = None;
                        return None;
                    }
                    KeyType::Esc => {
                        self.theme_picker = None;
                        let mut settings = SettingsUiState::new();
                        settings.max_visible = overlay_max_visible(self.term_height);
                        self.settings_ui = Some(settings);
                        return None;
                    }
                    KeyType::Runes if key.runes == ['q'] => {
                        self.theme_picker = None;
                        let mut settings = SettingsUiState::new();
                        settings.max_visible = overlay_max_visible(self.term_height);
                        self.settings_ui = Some(settings);
                        return None;
                    }
                    _ => {}
                }
                self.theme_picker = Some(picker);
                return None;
            }

            // /settings modal captures all input while active.
            if self.settings_ui.is_some() {
                let mut settings_ui = self
                    .settings_ui
                    .take()
                    .expect("checked settings_ui is_some");
                match key.key_type {
                    KeyType::Up => {
                        settings_ui.select_prev();
                        self.settings_ui = Some(settings_ui);
                        return None;
                    }
                    KeyType::Down => {
                        settings_ui.select_next();
                        self.settings_ui = Some(settings_ui);
                        return None;
                    }
                    KeyType::PgUp => {
                        settings_ui.select_page_up();
                        self.settings_ui = Some(settings_ui);
                        return None;
                    }
                    KeyType::PgDown => {
                        settings_ui.select_page_down();
                        self.settings_ui = Some(settings_ui);
                        return None;
                    }
                    KeyType::Runes if key.runes == ['k'] => {
                        settings_ui.select_prev();
                        self.settings_ui = Some(settings_ui);
                        return None;
                    }
                    KeyType::Runes if key.runes == ['j'] => {
                        settings_ui.select_next();
                        self.settings_ui = Some(settings_ui);
                        return None;
                    }
                    KeyType::Enter => {
                        if let Some(selected) = settings_ui.selected_entry() {
                            match selected {
                                SettingsUiEntry::Summary => {
                                    self.messages.push(ConversationMessage {
                                        role: MessageRole::System,
                                        content: self.format_settings_summary(),
                                        thinking: None,
                                        collapsed: false,
                                    });
                                    self.scroll_to_bottom();
                                    self.status_message =
                                        Some("Selected setting: Summary".to_string());
                                }
                                _ => {
                                    self.toggle_settings_entry(selected);
                                }
                            }
                        }
                        self.settings_ui = None;
                        return None;
                    }
                    KeyType::Esc => {
                        self.settings_ui = None;
                        self.status_message = Some("Settings cancelled".to_string());
                        return None;
                    }
                    KeyType::Runes if key.runes == ['q'] => {
                        self.settings_ui = None;
                        self.status_message = Some("Settings cancelled".to_string());
                        return None;
                    }
                    _ => {
                        self.settings_ui = Some(settings_ui);
                        return None;
                    }
                }
            }

            // Handle session picker navigation when overlay is open
            if let Some(ref mut picker) = self.session_picker {
                // If in delete confirmation mode, handle y/n/Esc/Enter
                if picker.confirm_delete {
                    match key.key_type {
                        KeyType::Runes if key.runes == ['y'] || key.runes == ['Y'] => {
                            picker.confirm_delete = false;
                            match picker.delete_selected() {
                                Ok(()) => {
                                    if picker.all_sessions.is_empty() {
                                        self.session_picker = None;
                                        self.status_message =
                                            Some("No sessions found for this project".to_string());
                                    } else if picker.sessions.is_empty() {
                                        picker.status_message =
                                            Some("No sessions match current filter.".to_string());
                                    } else {
                                        picker.status_message =
                                            Some("Session deleted.".to_string());
                                    }
                                }
                                Err(err) => {
                                    picker.status_message = Some(err.to_string());
                                }
                            }
                            return None;
                        }
                        KeyType::Runes if key.runes == ['n'] || key.runes == ['N'] => {
                            // Cancel delete
                            picker.confirm_delete = false;
                            picker.status_message = None;
                            return None;
                        }
                        KeyType::Esc => {
                            // Cancel delete
                            picker.confirm_delete = false;
                            picker.status_message = None;
                            return None;
                        }
                        _ => {
                            // Ignore other keys in confirmation mode
                            return None;
                        }
                    }
                }

                // Normal picker mode
                match key.key_type {
                    KeyType::Up => {
                        picker.select_prev();
                        return None;
                    }
                    KeyType::Down => {
                        picker.select_next();
                        return None;
                    }
                    KeyType::PgUp => {
                        picker.select_page_up();
                        return None;
                    }
                    KeyType::PgDown => {
                        picker.select_page_down();
                        return None;
                    }
                    KeyType::Runes if key.runes == ['k'] && !picker.has_query() => {
                        picker.select_prev();
                        return None;
                    }
                    KeyType::Runes if key.runes == ['j'] && !picker.has_query() => {
                        picker.select_next();
                        return None;
                    }
                    KeyType::Backspace => {
                        picker.pop_char();
                        return None;
                    }
                    KeyType::Enter => {
                        // Load the selected session
                        if let Some(session_meta) = picker.selected_session().cloned() {
                            self.session_picker = None;
                            return self.load_session_from_path(&session_meta.path);
                        }
                        return None;
                    }
                    KeyType::CtrlD => {
                        picker.confirm_delete = true;
                        picker.status_message =
                            Some("Delete session? Press y/n to confirm.".to_string());
                        return None;
                    }
                    KeyType::Esc => {
                        self.session_picker = None;
                        return None;
                    }
                    KeyType::Runes if key.runes == ['q'] && !picker.has_query() => {
                        self.session_picker = None;
                        return None;
                    }
                    KeyType::Runes => {
                        picker.push_chars(key.runes.iter().copied());
                        return None;
                    }
                    _ => {
                        // Ignore other keys while picker is open
                        return None;
                    }
                }
            }

            // Prompt navigation follows modal pickers so an arrow or Enter
            // cannot answer a card hidden behind a selector. It still takes
            // priority over editor bindings and completion acceptance.
            if self.handle_ask_card_navigation(key) || self.handle_extension_card_navigation(key) {
                return None;
            }

            // Handle autocomplete navigation when dropdown is open.
            //
            // Tab always accepts the highlighted item (selecting the first item
            // first when nothing is highlighted yet). Enter accepts only when
            // the user has actively navigated to a specific item — matching
            // the dropdown footer hint "Enter/Tab accept" and the convention
            // used by fzf, vim completion, Slack/IRC slash menus, etc. With
            // no active highlight, Enter falls through to submit the raw
            // editor contents as before.
            if self.autocomplete.open {
                match key.key_type {
                    KeyType::Up => {
                        self.autocomplete.select_prev();
                        return None;
                    }
                    KeyType::Down => {
                        self.autocomplete.select_next();
                        return None;
                    }
                    KeyType::Tab => {
                        if self.autocomplete.selected.is_none() {
                            self.autocomplete.select_next();
                        }
                        if let Some(item) = self.autocomplete.selected_item().cloned() {
                            self.accept_autocomplete(&item);
                        }
                        self.autocomplete.close();
                        return None;
                    }
                    KeyType::Enter => {
                        if let Some(item) = self.autocomplete.selected_item().cloned() {
                            self.accept_autocomplete(&item);
                            self.autocomplete.close();
                            return None;
                        }
                        self.autocomplete.close();
                    }
                    KeyType::Esc => {
                        self.autocomplete.close();
                        return None;
                    }
                    _ => {
                        // Close autocomplete on other keys, then process normally
                        self.autocomplete.close();
                    }
                }
            }

            // Handle bracketed paste (drag/drop paths, etc.) before keybindings.
            if key.paste && self.handle_paste_event(key) {
                return None;
            }

            // Convert KeyMsg to KeyBinding and resolve action
            if let Some(binding) = KeyBinding::from_bubbletea_key(key) {
                let candidates = self.keybindings.matching_actions(&binding);
                if let Some(action) = self.resolve_action(&candidates) {
                    // Dispatch action based on current state
                    if let Some(cmd) = self.handle_action(action, key) {
                        return Some(cmd);
                    }
                    // Action was handled but returned None (no command needed)
                    // Check if we should suppress forwarding to text area
                    if self.should_consume_action(action) {
                        return None;
                    }
                }

                // Extension shortcuts: check if unhandled key matches an extension shortcut
                if matches!(self.agent_state, AgentState::Idle) {
                    let key_id = binding.to_string().to_lowercase();
                    if let Some(manager) = &self.extensions
                        && manager.has_shortcut(&key_id)
                    {
                        return self.dispatch_extension_shortcut(&key_id);
                    }
                }
            }

            // Handle raw keys that don't map to actions but need special behavior
            // (e.g., text input handled by TextArea)
        }

        // Forward to appropriate component based on state. The editor owns
        // keystrokes while idle and, because an ask/approval card is answered
        // through this same editor, while such a card is pending mid-turn
        // (gh #229: the card rendered but every typed character went to the
        // spinner). Spinner ticks keep flowing to the spinner regardless: a
        // pending card never hides the tool-progress row.
        let editor_owns_input = (matches!(self.agent_state, AgentState::Idle)
            || self.has_pending_input_card())
            && msg.downcast_ref::<SpinnerTickMsg>().is_none();
        if editor_owns_input {
            let old_height = self.input.height();

            if let Some(key) = msg.downcast_ref::<KeyMsg>()
                && key.key_type == KeyType::Space
            {
                let mut key = key.clone();
                key.key_type = KeyType::Runes;
                key.runes = vec![' '];

                let result = BubbleteaModel::update(&mut self.input, Message::new(key));

                if self.input.height() != old_height {
                    self.refresh_conversation_viewport(self.follow_stream_tail);
                }

                self.maybe_trigger_autocomplete();
                return result;
            }
            let result = BubbleteaModel::update(&mut self.input, msg);

            if self.input.height() != old_height {
                self.refresh_conversation_viewport(self.follow_stream_tail);
            }

            // After text area update, check if we should trigger autocomplete
            self.maybe_trigger_autocomplete();

            result
        } else {
            // While processing, forward to spinner
            self.spinner.update(msg)
        }
    }
}

#[cfg(test)]
mod tests;
