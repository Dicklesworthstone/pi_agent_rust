use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use bubbles::list::{DefaultDelegate, Item as ListItem, List};

use crate::agent::{QueueMode, QueuedAgentMessage};
use crate::autocomplete::{
    AutocompleteCatalog, AutocompleteItem, AutocompleteProvider, AutocompleteResponse,
};
use crate::extensions::ExtensionUiRequest;
use crate::model::{ContentBlock, Message as ModelMessage};
use crate::models::OAuthConfig;
use crate::session::SiblingBranch;
use crate::session_index::{SessionIndex, SessionMeta};
use crate::session_picker::delete_session_file;
use crate::theme::Theme;
use serde_json::Value;

use super::tool_render::{sanitize_terminal_line, sanitize_terminal_text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingLoginKind {
    OAuth,
    ApiKey,
    /// Device flow (RFC 8628) — user completes browser authorization and Pi polls for token.
    DeviceFlow,
}

#[derive(Debug, Clone)]
pub(super) struct PendingOAuth {
    pub(super) provider: String,
    pub(super) kind: PendingLoginKind,
    pub(super) verifier: String,
    /// OAuth config for extension-registered providers (None for built-in like anthropic).
    pub(super) oauth_config: Option<OAuthConfig>,
    /// Device code for RFC 8628 device flow providers.
    pub(super) device_code: Option<String>,
    /// The redirect URI used in the authorization request (needed for token exchange per RFC 6749 §4.1.3).
    pub(super) redirect_uri: Option<String>,
}

/// The UI owns the listener and cancellation. Async workers only borrow a
/// control handle, so abandoning a login closes its callback socket at once.
pub(super) struct LoginAttempt {
    pub(super) id: String,
    pub(super) session_id: String,
    pub(super) auth_path: PathBuf,
    pub(super) callback: Option<crate::auth::OAuthCallbackServer>,
    pub(super) control: LoginAttemptControl,
    pub(super) submitting: bool,
}

impl LoginAttempt {
    pub(super) fn new(session_id: String, auth_path: PathBuf) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            session_id,
            auth_path,
            callback: None,
            control: LoginAttemptControl::new(),
            submitting: false,
        }
    }
}

impl Drop for LoginAttempt {
    fn drop(&mut self) {
        self.control.cancel();
    }
}

#[derive(Clone)]
pub(super) struct LoginAttemptControl {
    abort: crate::agent::AbortHandle,
    save_state: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl LoginAttemptControl {
    fn new() -> Self {
        let (abort, _) = crate::agent::AbortHandle::new();
        Self {
            abort,
            save_state: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
        }
    }

    pub(super) fn signal(&self) -> crate::agent::AbortSignal {
        self.abort.signal()
    }

    pub(super) fn cancel(&self) {
        let _ = self.save_state.compare_exchange(
            0,
            1,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        );
        self.abort.abort();
    }

    /// Cancellation wins until the blocking save transaction is admitted.
    /// Once admitted, durable I/O must finish even if its UI owner goes away.
    pub(super) fn admit_save(&self) -> bool {
        self.save_state
            .compare_exchange(
                0,
                2,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }
}

/// Tool output line count above which blocks auto-collapse.
pub(super) const TOOL_AUTO_COLLAPSE_THRESHOLD: usize = 20;
/// Number of preview lines to show when a tool block is collapsed.
pub(super) const TOOL_COLLAPSE_PREVIEW_LINES: usize = 5;

/// A message in the conversation history.
#[derive(Debug, Clone)]
pub struct ConversationMessage {
    pub role: MessageRole,
    pub content: String,
    pub thinking: Option<String>,
    /// Per-message collapse state for tool outputs.
    pub collapsed: bool,
}

impl ConversationMessage {
    /// Create a non-tool message (never collapsed).
    pub(super) const fn new(role: MessageRole, content: String, thinking: Option<String>) -> Self {
        Self {
            role,
            content,
            thinking,
            collapsed: false,
        }
    }

    /// Create a tool output message with auto-collapse for large outputs.
    pub(super) fn tool(content: String) -> Self {
        let line_count = memchr::memchr_iter(b'\n', content.as_bytes()).count() + 1;
        Self {
            role: MessageRole::Tool,
            content,
            thinking: None,
            collapsed: line_count > TOOL_AUTO_COLLAPSE_THRESHOLD,
        }
    }
}

/// Role of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRole {
    User,
    Assistant,
    Tool,
    System,
}

/// State of the agent processing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    /// Ready for input.
    Idle,
    /// Processing user request.
    Processing,
    /// Executing a tool.
    ToolRunning,
}

/// The classic editor owns the whole goal invocation, including the gaps
/// between its native prompts. A pause requested before publication must
/// still reach the eventual driver before that driver is first polled.
#[derive(Clone, Default)]
pub(super) struct GoalCancellation {
    state: std::sync::Arc<std::sync::Mutex<GoalCancellationState>>,
}

#[derive(Default)]
struct GoalCancellationState {
    control: Option<crate::goal::GoalControl>,
    paused: bool,
}

impl GoalCancellation {
    pub(super) fn is_paused(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paused
    }

    pub(super) fn publish(&self, control: crate::goal::GoalControl) {
        let pause = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pause = state.paused || state.control.is_some();
            if state.control.is_none() {
                state.control = Some(control.clone());
            }
            pause
        };
        if pause {
            control.pause();
        }
    }

    pub(super) fn pause(&self) {
        let control = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.paused = true;
            state.control.clone()
        };
        // Native abort can wake an event listener. Never hold the UI's
        // control mutex while invoking it.
        if let Some(control) = control {
            control.pause();
        }
    }
}

pub(super) struct GoalInvocation {
    pub(super) id: String,
    pub(super) owner_session_id: String,
    pub(super) cancellation: GoalCancellation,
}

impl Drop for GoalInvocation {
    fn drop(&mut self) {
        // A closed terminal cannot leave an autonomous goal running. Only
        // this UI owner has Drop semantics; task-side cancellation clones do
        // not pause a still-live invocation merely by going out of scope.
        self.cancellation.pause();
    }
}

/// Input mode for the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    /// Single-line input mode (default).
    SingleLine,
    /// Multi-line input mode (activated with Shift+Enter or \).
    MultiLine,
}

#[derive(Debug, Clone)]
pub enum PendingInput {
    Text(String),
    GeneratedText(String),
    /// Persisted native retry input keeps its block representation and has
    /// no freshly authored keyword-scan source, even for a single text block.
    RetryBlocks(Vec<ContentBlock>),
    Content(Vec<ContentBlock>),
    ContentWithKeywordSource {
        content: Vec<ContentBlock>,
        keyword_scan_source: String,
    },
    Continue,
}

/// Native input selected by `/fork`, owned by its destination session.
pub(super) struct ForkDraft {
    pub owner_session_id: String,
    pub branch_anchor: Option<String>,
    pub text: String,
    pub content: Vec<ContentBlock>,
}

pub(super) struct ReturnedForkInput {
    pub request_id: uuid::Uuid,
    pub draft: ForkDraft,
}

/// Autocomplete dropdown state.
#[derive(Debug)]
pub struct AutocompleteState {
    /// The autocomplete provider that generates suggestions.
    pub provider: AutocompleteProvider,
    /// Whether the dropdown is currently visible.
    pub open: bool,
    /// Current list of suggestions.
    pub items: Vec<AutocompleteItem>,
    /// Index of the currently selected item, or `None` when the popup is open
    /// but the user has not yet navigated with arrow keys / Tab.
    pub selected: Option<usize>,
    /// The range of text to replace when accepting a suggestion.
    pub replace_range: std::ops::Range<usize>,
    /// Maximum number of items to display in the dropdown.
    pub max_visible: usize,
}

impl AutocompleteState {
    pub const fn new(cwd: PathBuf, catalog: AutocompleteCatalog) -> Self {
        Self {
            provider: AutocompleteProvider::new(cwd, catalog),
            open: false,
            items: Vec::new(),
            selected: None,
            replace_range: 0..0,
            max_visible: 10,
        }
    }

    /// Attach the session workspace root handle (bd-cv653.3.12): @-file
    /// suggestions then span every additional root.
    pub(super) fn set_workspace(&mut self, workspace: crate::workspace::WorkspaceHandle) {
        self.provider.set_workspace(workspace);
        self.close();
    }

    pub fn close(&mut self) {
        self.open = false;
        self.items.clear();
        self.selected = None;
        self.replace_range = 0..0;
    }

    pub fn open_with(&mut self, response: AutocompleteResponse) {
        if response.items.is_empty() {
            self.close();
            return;
        }

        // Preserve the selected item across periodic refreshes when the edit
        // target range is unchanged. This keeps arrow-key navigation stable
        // while typing (e.g. `/model ...`) even if suggestions are recomputed.
        let previous_selection = if response.replace == self.replace_range {
            self.selected_item().cloned()
        } else {
            None
        };

        self.open = true;
        self.items = response.items;
        self.selected = previous_selection.and_then(|selected| {
            self.items.iter().position(|candidate| {
                candidate.kind == selected.kind
                    && candidate.insert == selected.insert
                    && candidate.label == selected.label
            })
        });
        self.replace_range = response.replace;
    }

    pub const fn select_next(&mut self) {
        if !self.items.is_empty() {
            self.selected = Some(match self.selected {
                Some(idx) => (idx + 1) % self.items.len(),
                None => 0,
            });
        }
    }

    pub fn select_prev(&mut self) {
        if !self.items.is_empty() {
            self.selected = Some(match self.selected {
                Some(idx) => idx.checked_sub(1).unwrap_or(self.items.len() - 1),
                None => self.items.len() - 1,
            });
        }
    }

    pub fn selected_item(&self) -> Option<&AutocompleteItem> {
        self.selected.and_then(|idx| self.items.get(idx))
    }

    /// Returns the scroll offset for the dropdown view given the number of
    /// rows actually visible (which the renderer may clamp below
    /// `max_visible` on short terminals — using `max_visible` here would let
    /// the highlighted item scroll out of the rendered window).
    pub const fn scroll_offset(&self, visible: usize) -> usize {
        match self.selected {
            Some(idx) if visible > 0 && idx >= visible => idx - visible + 1,
            _ => 0,
        }
    }
}

/// Session picker overlay state for /resume command.
#[derive(Debug)]
pub(super) struct SessionPickerOverlay {
    /// Full list of available sessions.
    pub(super) all_sessions: Vec<SessionMeta>,
    /// List of available sessions.
    pub(super) sessions: Vec<SessionMeta>,
    /// Query used for typed filtering.
    query: String,
    /// Index of the currently selected session.
    pub(super) selected: usize,
    /// Maximum number of sessions to display.
    pub(super) max_visible: usize,
    /// Whether we're in delete confirmation mode.
    pub(super) confirm_delete: bool,
    /// Status message to render in the picker overlay.
    pub(super) status_message: Option<String>,
    /// Base directory for session storage (used for index cleanup).
    sessions_root: Option<PathBuf>,
}

impl SessionPickerOverlay {
    pub(super) fn new_with_root(
        sessions: Vec<SessionMeta>,
        sessions_root: Option<PathBuf>,
    ) -> Self {
        Self {
            all_sessions: sessions.clone(),
            sessions,
            query: String::new(),
            selected: 0,
            max_visible: 10,
            confirm_delete: false,
            status_message: None,
            sessions_root,
        }
    }

    pub(super) const fn select_next(&mut self) {
        if !self.sessions.is_empty() {
            self.selected = (self.selected + 1) % self.sessions.len();
        }
    }

    pub(super) fn select_prev(&mut self) {
        if !self.sessions.is_empty() {
            self.selected = self
                .selected
                .checked_sub(1)
                .unwrap_or(self.sessions.len() - 1);
        }
    }

    pub(super) fn select_page_down(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        let step = self.max_visible.saturating_sub(1).max(1);
        self.selected = (self.selected + step).min(self.sessions.len().saturating_sub(1));
    }

    pub(super) fn select_page_up(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        let step = self.max_visible.saturating_sub(1).max(1);
        self.selected = self.selected.saturating_sub(step);
    }

    pub(super) fn selected_session(&self) -> Option<&SessionMeta> {
        self.sessions.get(self.selected)
    }

    pub(super) fn query(&self) -> &str {
        &self.query
    }

    pub(super) const fn has_query(&self) -> bool {
        !self.query.is_empty()
    }

    pub(super) fn push_chars<I: IntoIterator<Item = char>>(&mut self, chars: I) {
        let mut changed = false;
        for ch in chars {
            if !ch.is_control() {
                self.query.push(ch);
                changed = true;
            }
        }
        if changed {
            self.rebuild_filtered_sessions();
        }
    }

    pub(super) fn pop_char(&mut self) {
        if self.query.pop().is_some() {
            self.rebuild_filtered_sessions();
        }
    }

    /// Returns the scroll offset for the dropdown view.
    pub(super) const fn scroll_offset(&self) -> usize {
        if self.selected < self.max_visible {
            0
        } else {
            self.selected - self.max_visible + 1
        }
    }

    /// Remove the selected session from the list and adjust selection.
    pub(super) fn remove_selected(&mut self) {
        let Some(selected_session) = self.selected_session().cloned() else {
            return;
        };
        self.all_sessions
            .retain(|session| session.path != selected_session.path);
        self.rebuild_filtered_sessions();
        // Clear confirmation state
        self.confirm_delete = false;
    }

    pub(super) fn delete_selected(&mut self) -> crate::error::Result<()> {
        let Some(session_meta) = self.selected_session().cloned() else {
            return Ok(());
        };
        let path = PathBuf::from(&session_meta.path);
        delete_session_file(&path)?;
        if let Some(root) = self.sessions_root.as_ref() {
            let index = SessionIndex::for_sessions_root(root);
            let _ = index.delete_session_path(&path);
        }
        self.remove_selected();
        Ok(())
    }

    fn rebuild_filtered_sessions(&mut self) {
        let query = self.query.trim().to_ascii_lowercase();
        if query.is_empty() {
            self.sessions = self.all_sessions.clone();
        } else {
            self.sessions = self
                .all_sessions
                .iter()
                .filter(|session| Self::session_matches_query(session, &query))
                .cloned()
                .collect();
        }

        if self.sessions.is_empty() {
            self.selected = 0;
        } else if self.selected >= self.sessions.len() {
            self.selected = self.sessions.len() - 1;
        }
    }

    fn session_matches_query(session: &SessionMeta, query_lower: &str) -> bool {
        let in_name = session
            .name
            .as_deref()
            .is_some_and(|name| name.to_ascii_lowercase().contains(query_lower));
        let in_id = session.id.to_ascii_lowercase().contains(query_lower);
        let in_file_name = Path::new(&session.path)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|file_name| file_name.to_ascii_lowercase().contains(query_lower));
        let in_timestamp = session.timestamp.to_ascii_lowercase().contains(query_lower);
        let in_message_count = session.message_count.to_string().contains(query_lower);

        in_name || in_id || in_file_name || in_timestamp || in_message_count
    }
}

/// Settings selector overlay state for /settings command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsUiEntry {
    Summary,
    Theme,
    SteeringMode,
    FollowUpMode,
    EnableEval,
    EnableGithub,
    EnableSecurityScan,
    EnableSubagent,
    DefaultPermissive,
    QuietStartup,
    CollapseChangelog,
    HideThinkingBlock,
    ShowHardwareCursor,
    DoubleEscapeAction,
    EditorPaddingX,
    AutocompleteMaxVisible,
}

#[derive(Debug, Clone)]
pub(super) enum ThemePickerItem {
    BuiltIn(&'static str),
    File { path: PathBuf, name: String },
}

#[derive(Debug)]
pub(super) struct ThemePickerOverlay {
    pub(super) items: Vec<ThemePickerItem>,
    pub(super) selected: usize,
    pub(super) max_visible: usize,
}

impl ThemePickerOverlay {
    pub(super) fn new(cwd: &Path) -> Self {
        let mut items = Vec::new();
        items.push(ThemePickerItem::BuiltIn("dark"));
        items.push(ThemePickerItem::BuiltIn("light"));
        items.push(ThemePickerItem::BuiltIn("solarized"));
        items.extend(Theme::discover_themes(cwd).into_iter().map(|path| {
            let name = Theme::load(&path).map_or_else(
                |_| {
                    path.file_stem().map_or_else(
                        || "unknown".to_string(),
                        |s| s.to_string_lossy().to_string(),
                    )
                },
                |t| t.name,
            );
            ThemePickerItem::File { path, name }
        }));
        Self {
            items,
            selected: 0,
            max_visible: 10,
        }
    }

    pub(super) const fn select_next(&mut self) {
        if !self.items.is_empty() {
            self.selected = (self.selected + 1) % self.items.len();
        }
    }

    pub(super) fn select_prev(&mut self) {
        if !self.items.is_empty() {
            self.selected = self.selected.checked_sub(1).unwrap_or(self.items.len() - 1);
        }
    }

    pub(super) fn select_page_down(&mut self) {
        if self.items.is_empty() {
            return;
        }
        let step = self.max_visible.saturating_sub(1).max(1);
        self.selected = (self.selected + step).min(self.items.len().saturating_sub(1));
    }

    pub(super) fn select_page_up(&mut self) {
        if self.items.is_empty() {
            return;
        }
        let step = self.max_visible.saturating_sub(1).max(1);
        self.selected = self.selected.saturating_sub(step);
    }

    pub(super) const fn scroll_offset(&self) -> usize {
        if self.selected < self.max_visible {
            0
        } else {
            self.selected - self.max_visible + 1
        }
    }

    pub(super) fn selected_item(&self) -> Option<&ThemePickerItem> {
        self.items.get(self.selected)
    }
}

#[derive(Debug)]
pub(super) struct SettingsUiState {
    pub(super) entries: Vec<SettingsUiEntry>,
    pub(super) selected: usize,
    pub(super) max_visible: usize,
}

impl SettingsUiState {
    pub(super) fn new() -> Self {
        Self {
            entries: vec![
                SettingsUiEntry::Summary,
                SettingsUiEntry::Theme,
                SettingsUiEntry::SteeringMode,
                SettingsUiEntry::FollowUpMode,
                SettingsUiEntry::EnableEval,
                SettingsUiEntry::EnableGithub,
                SettingsUiEntry::EnableSecurityScan,
                SettingsUiEntry::EnableSubagent,
                SettingsUiEntry::DefaultPermissive,
                SettingsUiEntry::QuietStartup,
                SettingsUiEntry::CollapseChangelog,
                SettingsUiEntry::HideThinkingBlock,
                SettingsUiEntry::ShowHardwareCursor,
                SettingsUiEntry::DoubleEscapeAction,
                SettingsUiEntry::EditorPaddingX,
                SettingsUiEntry::AutocompleteMaxVisible,
            ],
            selected: 0,
            max_visible: 10,
        }
    }

    pub(super) const fn select_next(&mut self) {
        if !self.entries.is_empty() {
            self.selected = (self.selected + 1) % self.entries.len();
        }
    }

    pub(super) fn select_prev(&mut self) {
        if !self.entries.is_empty() {
            self.selected = self
                .selected
                .checked_sub(1)
                .unwrap_or(self.entries.len() - 1);
        }
    }

    pub(super) fn select_page_down(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let step = self.max_visible.saturating_sub(1).max(1);
        self.selected = (self.selected + step).min(self.entries.len().saturating_sub(1));
    }

    pub(super) fn select_page_up(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let step = self.max_visible.saturating_sub(1).max(1);
        self.selected = self.selected.saturating_sub(step);
    }

    pub(super) fn selected_entry(&self) -> Option<SettingsUiEntry> {
        self.entries.get(self.selected).copied()
    }

    pub(super) const fn scroll_offset(&self) -> usize {
        if self.selected < self.max_visible {
            0
        } else {
            self.selected - self.max_visible + 1
        }
    }
}

/// User action choices for a capability prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CapabilityAction {
    AllowOnce,
    AllowAlways,
    Deny,
    DenyAlways,
}

impl CapabilityAction {
    pub(super) const ALL: [Self; 4] = [
        Self::AllowOnce,
        Self::AllowAlways,
        Self::Deny,
        Self::DenyAlways,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::AllowOnce => "Allow Once",
            Self::AllowAlways => "Allow Always",
            Self::Deny => "Deny",
            Self::DenyAlways => "Deny Always",
        }
    }

    pub(super) const fn is_allow(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }

    pub(super) const fn is_persistent(self) -> bool {
        matches!(self, Self::AllowAlways | Self::DenyAlways)
    }
}

/// Modal overlay for extension capability prompts.
#[derive(Debug)]
pub(super) struct CapabilityPromptOverlay {
    /// The underlying UI request (used to send response).
    pub(super) request: ExtensionUiRequest,
    /// Extension that requested the capability.
    pub(super) extension_id: String,
    /// Capability being requested (e.g. "exec", "http").
    pub(super) capability: String,
    /// Human-readable description of what the capability does.
    pub(super) description: String,
    /// Which button is focused.
    pub(super) focused: usize,
    /// Monotonic generation bound to exactly one activation slot (bd-yllbn).
    ///
    /// Assigned once at enqueue time; expiry messages carry it so a stale or
    /// late wake can never resolve a different prompt's overlay.
    pub(super) generation: u64,
    /// Authoritative absolute expiry shared with the manager-side timeout.
    /// `None` = request carried no bounded budget (no timer rendered/fired).
    pub(super) expires_at: Option<std::time::Instant>,
    /// Cancellation signal for the single outstanding periodic wake owned by
    /// this request generation. Resolution/reset/quit wakes the command
    /// thread immediately instead of leaving a long sleeper behind.
    timer: CapabilityPromptTimer,
    /// Epoch for the timer command currently owned by this prompt.
    /// Promotion replaces a queued deadline wake with an active 1 Hz wake;
    /// already-enqueued messages from the old epoch are therefore inert.
    timer_generation: u64,
}

#[derive(Debug, Clone)]
pub(super) struct CapabilityPromptTimer {
    state: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl CapabilityPromptTimer {
    fn new() -> Self {
        Self {
            state: std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
        }
    }

    // Guard scope is deliberate; tightening drops would change lock-hold semantics.
    #[allow(clippy::significant_drop_tightening)]
    pub(super) fn cancel(&self) {
        let (cancelled, wake) = &*self.state;
        let mut cancelled = cancelled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *cancelled = true;
        wake.notify_all();
    }

    /// Wait for one redraw interval. Returns false when lifecycle cleanup
    /// cancelled this generation before the interval elapsed.
    // Guard scope is deliberate; tightening drops would change lock-hold semantics.
    #[allow(clippy::significant_drop_tightening)]
    pub(super) fn wait(&self, delay: std::time::Duration) -> bool {
        let (cancelled, wake) = &*self.state;
        let cancelled = cancelled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *cancelled {
            return false;
        }
        let (cancelled, timed_out) = wake
            .wait_timeout_while(cancelled, delay, |cancelled| !*cancelled)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !*cancelled && timed_out.timed_out()
    }
}

impl CapabilityPromptOverlay {
    pub(super) fn from_request(request: ExtensionUiRequest) -> Self {
        let (extension_id, capability) = request
            .capability_prompt_identity()
            .map_or(("<unknown>", "unknown"), |(extension_id, capability)| {
                (extension_id, capability)
            });
        // Extension-provided labels and descriptions are rendered directly by
        // the terminal UI. Strip escape/control sequences at the trust
        // boundary so a capability prompt cannot move the cursor, rewrite the
        // screen, or smuggle an OSC/DCS payload into the terminal.
        let extension_id = sanitize_terminal_line(extension_id).into_owned();
        let capability = sanitize_terminal_line(capability).into_owned();
        let description = request
            .payload
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(String::new, |message| {
                sanitize_terminal_text(message).into_owned()
            });
        // The manager binds this once before publication. Consuming the exact
        // monotonic value here prevents channel/queue delay from restarting
        // the visible countdown after the manager's budget has already run.
        let expires_at = request.deadline();
        Self {
            request,
            extension_id,
            capability,
            description,
            focused: 0,
            generation: 0,
            expires_at,
            timer: CapabilityPromptTimer::new(),
            timer_generation: 0,
        }
    }

    pub(super) fn cancel_timer(&self) {
        self.timer.cancel();
    }

    pub(super) fn timer(&self) -> CapabilityPromptTimer {
        self.timer.clone()
    }

    pub(super) const fn timer_generation(&self) -> u64 {
        self.timer_generation
    }

    pub(super) fn restart_timer(&mut self) {
        self.timer.cancel();
        self.timer = CapabilityPromptTimer::new();
        self.timer_generation = self.timer_generation.wrapping_add(1);
    }

    pub(super) fn has_time_remaining(&self, now: std::time::Instant) -> bool {
        self.expires_at.is_some_and(|deadline| deadline > now)
    }

    /// Whole seconds left on the countdown, clamped at zero.
    pub(super) fn remaining_secs(&self, now: std::time::Instant) -> Option<u32> {
        let remaining = self.expires_at?.saturating_duration_since(now);
        let rounded_up = remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() > 0));
        Some(u32::try_from(rounded_up).unwrap_or(u32::MAX))
    }

    pub(super) const fn focus_next(&mut self) {
        self.focused = (self.focused + 1) % CapabilityAction::ALL.len();
    }

    pub(super) fn focus_prev(&mut self) {
        self.focused = self
            .focused
            .checked_sub(1)
            .unwrap_or(CapabilityAction::ALL.len() - 1);
    }

    pub(super) const fn selected_action(&self) -> CapabilityAction {
        CapabilityAction::ALL[self.focused]
    }

    /// Returns `true` if this is a capability-specific confirm prompt (not a
    /// generic extension confirm).
    pub(super) const fn is_capability_prompt(request: &ExtensionUiRequest) -> bool {
        request.is_capability_prompt()
    }
}

/// Runtime state for extension-driven `ui.custom()` overlays.
#[derive(Debug, Clone, Default)]
pub(super) struct ExtensionCustomOverlay {
    /// Extension that owns the active custom overlay.
    pub(super) extension_id: Option<String>,
    /// Optional overlay title.
    pub(super) title: Option<String>,
    /// Latest rendered frame lines.
    pub(super) lines: Vec<String>,
}

/// Branch picker overlay for quick branch switching (Ctrl+B).
#[derive(Debug)]
pub(super) struct BranchPickerOverlay {
    /// Sibling branches at the nearest fork point.
    pub(super) branches: Vec<SiblingBranch>,
    /// Which branch is currently selected in the picker.
    pub(super) selected: usize,
    /// Maximum visible rows before scrolling.
    pub(super) max_visible: usize,
}

impl BranchPickerOverlay {
    pub(super) fn new(branches: Vec<SiblingBranch>) -> Self {
        let current_idx = branches.iter().position(|b| b.is_current).unwrap_or(0);
        Self {
            branches,
            selected: current_idx,
            max_visible: 10,
        }
    }

    pub(super) const fn select_next(&mut self) {
        if !self.branches.is_empty() {
            self.selected = (self.selected + 1) % self.branches.len();
        }
    }

    pub(super) fn select_prev(&mut self) {
        if !self.branches.is_empty() {
            self.selected = self
                .selected
                .checked_sub(1)
                .unwrap_or(self.branches.len() - 1);
        }
    }

    pub(super) fn select_page_down(&mut self) {
        if self.branches.is_empty() {
            return;
        }
        let step = self.max_visible.saturating_sub(1).max(1);
        self.selected = (self.selected + step).min(self.branches.len().saturating_sub(1));
    }

    pub(super) fn select_page_up(&mut self) {
        if self.branches.is_empty() {
            return;
        }
        let step = self.max_visible.saturating_sub(1).max(1);
        self.selected = self.selected.saturating_sub(step);
    }

    pub(super) const fn scroll_offset(&self) -> usize {
        if self.selected < self.max_visible {
            0
        } else {
            self.selected - self.max_visible + 1
        }
    }

    pub(super) fn selected_branch(&self) -> Option<&SiblingBranch> {
        self.branches.get(self.selected)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueuedMessageKind {
    Steering,
    FollowUp,
}

#[derive(Debug)]
pub(super) struct InteractiveMessageQueue {
    pub(super) steering: VecDeque<QueuedAgentMessage>,
    pub(super) follow_up: VecDeque<QueuedAgentMessage>,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
}

impl InteractiveMessageQueue {
    pub(super) const fn new(steering_mode: QueueMode, follow_up_mode: QueueMode) -> Self {
        Self {
            steering: VecDeque::new(),
            follow_up: VecDeque::new(),
            steering_mode,
            follow_up_mode,
        }
    }

    pub(super) const fn set_modes(&mut self, steering_mode: QueueMode, follow_up_mode: QueueMode) {
        self.steering_mode = steering_mode;
        self.follow_up_mode = follow_up_mode;
    }

    pub(super) fn push_steering(&mut self, message: QueuedAgentMessage) {
        self.steering.push_back(message);
    }

    pub(super) fn push_follow_up(&mut self, message: QueuedAgentMessage) {
        self.follow_up.push_back(message);
    }

    pub(super) fn pop_steering(&mut self) -> Vec<QueuedAgentMessage> {
        self.pop_kind(QueuedMessageKind::Steering)
    }

    pub(super) fn pop_follow_up(&mut self) -> Vec<QueuedAgentMessage> {
        self.pop_kind(QueuedMessageKind::FollowUp)
    }

    fn pop_kind(&mut self, kind: QueuedMessageKind) -> Vec<QueuedAgentMessage> {
        let (queue, mode) = match kind {
            QueuedMessageKind::Steering => (&mut self.steering, self.steering_mode),
            QueuedMessageKind::FollowUp => (&mut self.follow_up, self.follow_up_mode),
        };
        match mode {
            QueueMode::All => queue.drain(..).collect(),
            QueueMode::OneAtATime => queue.pop_front().into_iter().collect(),
        }
    }

    pub(super) fn clear_all(&mut self) -> (Vec<QueuedAgentMessage>, Vec<QueuedAgentMessage>) {
        let steering = self.steering.drain(..).collect();
        let follow_up = self.follow_up.drain(..).collect();
        (steering, follow_up)
    }

    pub(super) fn pending_count(&self) -> usize {
        self.steering.len().saturating_add(self.follow_up.len())
    }

    pub(super) fn steering_len(&self) -> usize {
        self.steering.len()
    }

    pub(super) fn follow_up_len(&self) -> usize {
        self.follow_up.len()
    }

    pub(super) fn steering_front(&self) -> Option<&str> {
        self.steering
            .front()
            .and_then(QueuedAgentMessage::text_for_display)
    }

    pub(super) fn follow_up_front(&self) -> Option<&str> {
        self.follow_up
            .front()
            .and_then(QueuedAgentMessage::text_for_display)
    }
}

#[cfg(test)]
mod interactive_message_queue_tests {
    use super::*;
    use crate::model::{UserContent, UserMessage};

    fn user_message(text: &str) -> ModelMessage {
        ModelMessage::User(UserMessage {
            content: UserContent::Text(text.to_string()),
            timestamp: 0,
        })
    }

    #[test]
    fn queue_keeps_authored_source_separate_from_provider_payload() {
        let mut queue = InteractiveMessageQueue::new(QueueMode::OneAtATime, QueueMode::OneAtATime);
        queue.push_steering(QueuedAgentMessage::authored(
            user_message("generated ultrathink workflowz bytes"),
            "please orchestrate this",
        ));

        assert_eq!(queue.steering_front(), Some("please orchestrate this"));
        let queued = queue.pop_steering();
        assert_eq!(queued.len(), 1);
        assert_eq!(
            queued[0].keyword_scan_source(),
            Some("please orchestrate this")
        );
        assert!(matches!(
            queued[0].message(),
            ModelMessage::User(UserMessage {
                content: UserContent::Text(text),
                ..
            }) if text == "generated ultrathink workflowz bytes"
        ));
    }

    #[test]
    fn generated_queue_entry_is_suppressed_but_still_previewable() {
        let mut queue = InteractiveMessageQueue::new(QueueMode::OneAtATime, QueueMode::OneAtATime);
        queue.push_follow_up(QueuedAgentMessage::generated(user_message(
            "ultrathink from extension",
        )));

        assert_eq!(queue.follow_up_front(), Some("ultrathink from extension"));
        let queued = queue.pop_follow_up();
        assert_eq!(queued[0].keyword_scan_source(), None);
    }
}

#[derive(Debug)]
pub(super) struct InjectedMessageQueue {
    steering: VecDeque<ModelMessage>,
    follow_up: VecDeque<ModelMessage>,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
}

impl InjectedMessageQueue {
    pub(super) const fn new(steering_mode: QueueMode, follow_up_mode: QueueMode) -> Self {
        Self {
            steering: VecDeque::new(),
            follow_up: VecDeque::new(),
            steering_mode,
            follow_up_mode,
        }
    }

    pub(super) const fn set_modes(&mut self, steering_mode: QueueMode, follow_up_mode: QueueMode) {
        self.steering_mode = steering_mode;
        self.follow_up_mode = follow_up_mode;
    }

    fn push_kind(&mut self, kind: QueuedMessageKind, message: ModelMessage) {
        match kind {
            QueuedMessageKind::Steering => self.steering.push_back(message),
            QueuedMessageKind::FollowUp => self.follow_up.push_back(message),
        }
    }

    pub(super) fn push_steering(&mut self, message: ModelMessage) {
        self.push_kind(QueuedMessageKind::Steering, message);
    }

    pub(super) fn push_follow_up(&mut self, message: ModelMessage) {
        self.push_kind(QueuedMessageKind::FollowUp, message);
    }

    fn pop_kind(&mut self, kind: QueuedMessageKind) -> Vec<ModelMessage> {
        let (queue, mode) = match kind {
            QueuedMessageKind::Steering => (&mut self.steering, self.steering_mode),
            QueuedMessageKind::FollowUp => (&mut self.follow_up, self.follow_up_mode),
        };
        match mode {
            QueueMode::All => queue.drain(..).collect(),
            QueueMode::OneAtATime => queue.pop_front().into_iter().collect(),
        }
    }

    pub(super) fn pop_steering(&mut self) -> Vec<ModelMessage> {
        self.pop_kind(QueuedMessageKind::Steering)
    }

    pub(super) fn pop_follow_up(&mut self) -> Vec<ModelMessage> {
        self.pop_kind(QueuedMessageKind::FollowUp)
    }

    pub(super) fn pending_count(&self) -> usize {
        self.steering.len().saturating_add(self.follow_up.len())
    }
}

#[derive(Debug, Clone)]
pub(super) struct HistoryItem {
    pub(super) value: String,
}

impl ListItem for HistoryItem {
    fn filter_value(&self) -> &str {
        &self.value
    }
}

#[derive(Clone)]
pub(super) struct HistoryList {
    // We never render the list UI; we use it as a battle-tested cursor+navigation model.
    // The final item is always a sentinel representing "empty input".
    list: List<HistoryItem, DefaultDelegate>,
}

impl HistoryList {
    pub(super) fn new() -> Self {
        let mut list = List::new(
            vec![HistoryItem {
                value: String::new(),
            }],
            DefaultDelegate::new(),
            0,
            0,
        );

        // Keep behavior minimal/predictable for now; this is used as an index model.
        list.filtering_enabled = false;
        list.infinite_scrolling = false;

        // Start at the "empty input" sentinel.
        list.select(0);

        Self { list }
    }

    pub(super) fn entries(&self) -> &[HistoryItem] {
        let items = self.list.items();
        if items.len() <= 1 {
            return &[];
        }
        &items[..items.len().saturating_sub(1)]
    }

    pub(super) fn has_entries(&self) -> bool {
        !self.entries().is_empty()
    }

    pub(super) fn cursor_is_empty(&self) -> bool {
        // Sentinel is always the final item.
        self.list.index() + 1 == self.list.items().len()
    }

    pub(super) fn reset_cursor(&mut self) {
        let last = self.list.items().len().saturating_sub(1);
        self.list.select(last);
    }

    pub(super) fn push(&mut self, value: String) {
        let mut items = self.entries().to_vec();
        items.push(HistoryItem { value });
        items.push(HistoryItem {
            value: String::new(),
        });

        self.list.set_items(items);
        self.reset_cursor();
    }

    pub(super) fn cursor_up(&mut self) {
        self.list.cursor_up();
    }

    pub(super) fn cursor_down(&mut self) {
        self.list.cursor_down();
    }

    pub(super) fn selected_value(&self) -> &str {
        self.list
            .selected_item()
            .map_or("", |item| item.value.as_str())
    }
}

/// Progress metrics emitted by long-running tools (e.g. bash).
#[derive(Debug, Clone)]
pub(super) struct ToolProgress {
    pub(super) started_at: std::time::Instant,
    pub(super) elapsed_ms: u128,
    pub(super) line_count: usize,
    pub(super) byte_count: usize,
    pub(super) timeout_ms: Option<u64>,
}

impl ToolProgress {
    pub(super) fn new() -> Self {
        Self {
            started_at: std::time::Instant::now(),
            elapsed_ms: 0,
            line_count: 0,
            byte_count: 0,
            timeout_ms: None,
        }
    }

    /// Update from a `details.progress` JSON object emitted by tool callbacks.
    pub(super) fn update_from_details(&mut self, details: Option<&Value>) {
        // Always update elapsed from wall clock as fallback.
        self.elapsed_ms = self.started_at.elapsed().as_millis();

        let Some(details) = details else {
            return;
        };
        if let Some(progress) = details.get("progress") {
            if let Some(v) = progress.get("elapsedMs").and_then(Value::as_u64) {
                self.elapsed_ms = u128::from(v);
            }
            if let Some(v) = progress.get("lineCount").and_then(Value::as_u64) {
                #[allow(clippy::cast_possible_truncation)]
                let count = v as usize;
                self.line_count = count;
            }
            if let Some(v) = progress.get("byteCount").and_then(Value::as_u64) {
                #[allow(clippy::cast_possible_truncation)]
                let count = v as usize;
                self.byte_count = count;
            }
            if let Some(v) = progress.get("timeoutMs").and_then(Value::as_u64) {
                self.timeout_ms = Some(v);
            }
        }
    }
}

/// Format a count with K/M suffix for compact display.
#[allow(clippy::cast_precision_loss)]
pub(super) fn format_count(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_item(id: &str) -> AutocompleteItem {
        AutocompleteItem {
            kind: crate::autocomplete::AutocompleteItemKind::Model,
            label: id.to_string(),
            insert: id.to_string(),
            description: None,
        }
    }

    fn response(
        replace_range: std::ops::Range<usize>,
        items: impl IntoIterator<Item = &'static str>,
    ) -> AutocompleteResponse {
        AutocompleteResponse {
            replace: replace_range,
            items: items.into_iter().map(model_item).collect(),
        }
    }

    #[test]
    fn autocomplete_refresh_preserves_selected_item_when_replace_range_unchanged() {
        let mut state = AutocompleteState::new(PathBuf::from("."), AutocompleteCatalog::default());
        state.open_with(response(0..6, ["gpt-4o", "gpt-5.2", "claude-opus-4-5"]));

        state.select_next();
        state.select_next();
        assert_eq!(
            state.selected_item().map(|item| item.label.as_str()),
            Some("gpt-5.2")
        );

        // Recompute suggestions (same replace range) in a different order.
        state.open_with(response(0..6, ["claude-opus-4-5", "gpt-5.2", "gpt-4o"]));

        assert_eq!(
            state.selected_item().map(|item| item.label.as_str()),
            Some("gpt-5.2")
        );
    }

    #[test]
    fn autocomplete_refresh_clears_selection_when_replace_range_changes() {
        let mut state = AutocompleteState::new(PathBuf::from("."), AutocompleteCatalog::default());
        state.open_with(response(0..6, ["gpt-4o", "gpt-5.2"]));
        state.select_next();
        assert_eq!(
            state.selected_item().map(|item| item.label.as_str()),
            Some("gpt-4o")
        );

        // Cursor/token moved: replace range changed, so selection should reset.
        state.open_with(response(2..8, ["gpt-4o", "gpt-5.2"]));
        assert!(state.selected_item().is_none());
    }

    #[test]
    fn autocomplete_refresh_clears_selection_when_selected_item_disappears() {
        let mut state = AutocompleteState::new(PathBuf::from("."), AutocompleteCatalog::default());
        state.open_with(response(0..6, ["gpt-4o", "gpt-5.2"]));
        state.select_next();
        state.select_next();
        assert_eq!(
            state.selected_item().map(|item| item.label.as_str()),
            Some("gpt-5.2")
        );

        // Selected suggestion no longer present after refresh.
        state.open_with(response(0..6, ["gpt-4o"]));
        assert!(state.selected_item().is_none());
    }

    #[test]
    fn autocomplete_scroll_offset_tracks_clamped_visible_window() {
        let mut state = AutocompleteState::new(PathBuf::from("."), AutocompleteCatalog::default());
        state.open_with(response(
            0..1,
            ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"],
        ));
        // Navigate to index 5.
        for _ in 0..6 {
            state.select_next();
        }
        assert_eq!(state.selected, Some(5));
        // Full-height window (max_visible = 10): no scrolling needed.
        assert_eq!(state.scroll_offset(state.max_visible), 0);
        // Short terminal clamps the window to 3 rows: the offset must follow
        // the selection so the highlighted item stays inside the window.
        let offset = state.scroll_offset(3);
        assert_eq!(offset, 3);
        assert!((offset..offset + 3).contains(&5));
        // Degenerate zero-height window must not underflow.
        assert_eq!(state.scroll_offset(0), 0);
    }

    #[test]
    fn settings_ui_includes_default_permissive_toggle() {
        let state = SettingsUiState::new();
        assert!(state.entries.contains(&SettingsUiEntry::DefaultPermissive));
    }

    #[test]
    fn settings_ui_includes_all_persistent_optional_tool_toggles() {
        let state = SettingsUiState::new();
        for entry in [
            SettingsUiEntry::EnableEval,
            SettingsUiEntry::EnableGithub,
            SettingsUiEntry::EnableSecurityScan,
            SettingsUiEntry::EnableSubagent,
        ] {
            assert!(state.entries.contains(&entry), "{entry:?}");
        }
    }
}
