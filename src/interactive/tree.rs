use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use asupersync::sync::OwnedMutexGuard;

use crate::model::{ContentBlock, UserContent};
use crate::session::{Session, SessionEntry, SessionMessage};
use crate::theme::TuiStyles;
use serde_json::json;

use super::conversation::{assistant_content_to_text, user_content_to_text};
use super::{
    AgentState, Cmd, ConversationMessage, EXTENSION_EVENT_TIMEOUT_MS, MessageRole, PiApp, PiMsg,
    conversation_from_session,
};

#[derive(Debug, Clone)]
pub(super) enum TreeUiState {
    Selector(TreeSelectorState),
    SummaryPrompt(TreeSummaryPromptState),
    CustomPrompt(TreeCustomPromptState),
}

#[derive(Debug, Clone)]
pub(super) struct TreeSelectorRow {
    pub(super) id: String,
    pub(super) parent_id: Option<String>,
    pub(super) display: String,
    pub(super) resubmit_text: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct TreeSelectorState {
    pub(super) rows: Vec<TreeSelectorRow>,
    pub(super) selected: usize,
    pub(super) scroll: usize,
    pub(super) max_visible_lines: usize,
    pub(super) label: Option<String>,
    pub(super) user_only: bool,
    pub(super) show_all: bool,
    pub(super) current_leaf_id: Option<String>,
    pub(super) last_selected_id: Option<String>,
    parent_by_id: HashMap<String, Option<String>>,
}

#[derive(Debug, Clone)]
pub(super) struct PendingTreeNavigation {
    pub(super) session_id: String,
    pub(super) old_leaf_id: Option<String>,
    pub(super) new_leaf_id: Option<String>,
    pub(super) editor_text: Option<String>,
    pub(super) entries_to_summarize: Vec<SessionEntry>,
    pub(super) summary_from_id: String,
    pub(super) api_key_present: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TreeSummaryChoice {
    NoSummary,
    Summarize,
    SummarizeWithCustomPrompt,
}

impl TreeSummaryChoice {
    pub(super) const fn all() -> [Self; 3] {
        [
            Self::NoSummary,
            Self::Summarize,
            Self::SummarizeWithCustomPrompt,
        ]
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::NoSummary => "No summary",
            Self::Summarize => "Summarize",
            Self::SummarizeWithCustomPrompt => "Summarize with custom prompt",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct TreeSummaryPromptState {
    pub(super) pending: PendingTreeNavigation,
    pub(super) selected: usize,
}

#[derive(Debug, Clone)]
pub(super) struct TreeCustomPromptState {
    pub(super) pending: PendingTreeNavigation,
    pub(super) instructions: String,
}

impl TreeSelectorState {
    pub(super) fn new(
        session: &Session,
        term_height: usize,
        initial_selected_id: Option<&str>,
        label: Option<String>,
    ) -> Self {
        let max_visible_lines = (term_height / 2).max(5);
        let current_leaf_id = session.leaf_id.clone();

        let mut state = Self {
            rows: Vec::new(),
            selected: 0,
            scroll: 0,
            max_visible_lines,
            label,
            user_only: false,
            show_all: false,
            current_leaf_id,
            last_selected_id: None,
            parent_by_id: HashMap::new(),
        };

        state.rebuild(session);

        let target_id = initial_selected_id.or(state.current_leaf_id.as_deref());
        state.selected = state.find_nearest_visible_index(target_id);
        state.last_selected_id = state.rows.get(state.selected).map(|row| row.id.clone());
        state.ensure_scroll_visible();
        state
    }

    pub(super) fn rebuild(&mut self, session: &Session) {
        (self.rows, self.parent_by_id) = build_tree_selector_rows(
            session,
            self.user_only,
            self.show_all,
            self.current_leaf_id.as_deref(),
        );

        if self.rows.is_empty() {
            self.selected = 0;
            self.scroll = 0;
        } else {
            let target = self
                .last_selected_id
                .as_deref()
                .or(self.current_leaf_id.as_deref());
            self.selected = self.find_nearest_visible_index(target);
            self.last_selected_id = self.rows.get(self.selected).map(|row| row.id.clone());
            self.ensure_scroll_visible();
        }
    }

    fn ensure_scroll_visible(&mut self) {
        if self.rows.is_empty() {
            self.scroll = 0;
            return;
        }

        let max_visible = self.max_visible_lines.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + max_visible {
            self.scroll = self.selected + 1 - max_visible;
        }
    }

    pub(super) fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let max_index = self.rows.len() - 1;
        if delta.is_negative() {
            self.selected = self.selected.saturating_sub(delta.unsigned_abs());
        } else {
            let delta = usize::try_from(delta).unwrap_or(usize::MAX);
            self.selected = self.selected.saturating_add(delta).min(max_index);
        }
        self.last_selected_id = self.rows.get(self.selected).map(|row| row.id.clone());
        self.ensure_scroll_visible();
    }

    fn find_nearest_visible_index(&self, target_id: Option<&str>) -> usize {
        if self.rows.is_empty() {
            return 0;
        }

        let visible: HashMap<&str, usize> = self
            .rows
            .iter()
            .enumerate()
            .map(|(idx, row)| (row.id.as_str(), idx))
            .collect();

        let mut current = target_id.map(str::to_string);
        while let Some(id) = current.take() {
            if let Some(&idx) = visible.get(id.as_str()) {
                return idx;
            }
            current = self.parent_by_id.get(&id).and_then(Clone::clone);
        }

        self.rows.len().saturating_sub(1)
    }
}

pub(super) fn resolve_tree_selector_initial_id(session: &Session, args: &str) -> Option<String> {
    let arg = args.trim();
    if arg.is_empty() {
        return None;
    }

    // Backwards compatible: `/tree <index>` where index refers to leaf list.
    if let Ok(index) = arg.parse::<usize>() {
        let leaves = session.list_leaves();
        if index > 0 && index <= leaves.len() {
            return Some(leaves[index - 1].clone());
        }
        return None;
    }

    if session.get_entry(arg).is_some() {
        return Some(arg.to_string());
    }

    // Prefix match (only if unambiguous).
    let matches = session
        .entries
        .iter()
        .filter_map(|entry| entry.base_id().cloned())
        .filter(|id| id.starts_with(arg))
        .take(2)
        .collect::<Vec<_>>();
    if matches.len() == 1 {
        return Some(matches[0].clone());
    }

    None
}

/// A user message `/fork` can branch from. Shared with the FTUI stack.
#[derive(Debug, Clone)]
pub struct ForkCandidate {
    pub id: String,
    pub summary: String,
}

/// `/fork list`: the numbered candidates, as both stacks print them.
pub fn format_fork_candidates(candidates: &[ForkCandidate]) -> String {
    let list = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| format!("  {}. {} - {}", i + 1, c.id, c.summary))
        .collect::<Vec<_>>()
        .join("\n");
    format!("Forkable user messages (use /fork <id|index>):\n{list}")
}

/// Resolve `/fork [args]` against the candidates: empty picks the latest user
/// message, a number is a 1-based index, anything else is an id or unique id
/// prefix. The error is the message to show.
pub fn select_fork_candidate(
    candidates: &[ForkCandidate],
    args: &str,
) -> Result<ForkCandidate, String> {
    let Some(last) = candidates.last() else {
        return Err("No user messages to fork from".to_string());
    };
    if args.is_empty() {
        return Ok(last.clone());
    }
    select_by_index_or_id(candidates, args, |c| &c.id, "user message")
}

/// A number is a 1-based index; anything else is an id or unique id prefix.
fn select_by_index_or_id<T: Clone>(
    items: &[T],
    args: &str,
    id: impl Fn(&T) -> &str,
    noun: &str,
) -> Result<T, String> {
    if let Ok(index) = args.parse::<usize>() {
        return index
            .checked_sub(1)
            .and_then(|position| items.get(position))
            .cloned()
            .ok_or_else(|| format!("Invalid index: {index} (1-{})", items.len()));
    }
    let matches = items
        .iter()
        .filter(|item| id(item).starts_with(args))
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Err(format!("No {noun} id matches \"{args}\"")),
        [only] => Ok((*only).clone()),
        many => Err(format!("Ambiguous id \"{args}\" (matches {})", many.len())),
    }
}

fn user_summary(content: &UserContent) -> String {
    let text = user_content_to_text(content);
    let first_line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    if first_line.is_empty() {
        "(empty)".to_string()
    } else {
        super::truncate(first_line, 80)
    }
}

pub fn fork_candidates(session: &Session) -> Vec<ForkCandidate> {
    let mut out = Vec::new();

    for entry in session.entries_for_current_path() {
        let SessionEntry::Message(message_entry) = entry else {
            continue;
        };

        let Some(id) = message_entry.base.id.as_ref() else {
            continue;
        };

        let SessionMessage::User { content, .. } = &message_entry.message else {
            continue;
        };

        out.push(ForkCandidate {
            id: id.clone(),
            summary: user_summary(content),
        });
    }

    out
}

/// The tip of one session branch, for the FTUI `/tree` (the classic stack
/// has the interactive selector instead).
#[derive(Debug, Clone)]
pub struct BranchCandidate {
    pub leaf_id: String,
    /// First line of the branch's latest user message.
    pub summary: String,
    /// This tip is the current leaf.
    pub current: bool,
}

/// Every branch tip, oldest first.
pub fn branch_candidates(session: &Session) -> Vec<BranchCandidate> {
    let current = session.leaf_id();
    session
        .list_leaves()
        .into_iter()
        .map(|leaf_id| {
            let summary = session
                .get_path_to_entry(&leaf_id)
                .iter()
                .rev()
                .find_map(|id| match session.get_entry(id)? {
                    SessionEntry::Message(entry) => match &entry.message {
                        SessionMessage::User { content, .. } => Some(user_summary(content)),
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap_or_else(|| "(no user message)".to_string());
            BranchCandidate {
                current: current == Some(leaf_id.as_str()),
                leaf_id,
                summary,
            }
        })
        .collect()
}

/// FTUI `/tree`: the numbered branches and how to switch.
pub fn format_branch_candidates(candidates: &[BranchCandidate], entry_count: usize) -> String {
    if candidates.is_empty() {
        return format!("Session tree: no branches, {entry_count} entries");
    }
    let list = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let marker = if c.current { "  <- current" } else { "" };
            format!("  {}. {} - {}{marker}", i + 1, c.leaf_id, c.summary)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let position = if candidates.iter().any(|c| c.current) {
        ""
    } else {
        "\nYou are partway along a branch (after a rewind); new messages start a new one."
    };
    format!(
        "Session tree: {} branch(es), {entry_count} entries. Switch with /tree <index|id>:\n{list}{position}",
        candidates.len()
    )
}

/// Resolve `/tree <args>`: a 1-based index, or a leaf id or unique prefix.
pub fn select_branch_candidate(
    candidates: &[BranchCandidate],
    args: &str,
) -> Result<BranchCandidate, String> {
    if candidates.is_empty() {
        return Err("This session has no branches yet".to_string());
    }
    select_by_index_or_id(candidates, args, |c| &c.leaf_id, "branch")
}

impl PiApp {
    #[allow(clippy::too_many_lines)]
    pub(super) fn handle_slash_fork(&mut self, args: &str) -> Option<Cmd> {
        if let Some(reason) = self.session_transition_blocker() {
            self.status_message = Some(reason.to_string());
            return None;
        }

        let candidates = if let Ok(mut session_guard) = self.session.try_lock() {
            session_guard.ensure_entry_ids();
            fork_candidates(&session_guard)
        } else {
            self.status_message = Some("Session busy; try again".to_string());
            return None;
        };
        if candidates.is_empty() {
            self.status_message = Some("No user messages to fork from".to_string());
            return None;
        }

        if args.eq_ignore_ascii_case("list") || args.eq_ignore_ascii_case("ls") {
            self.messages.push(ConversationMessage {
                role: MessageRole::System,
                content: format_fork_candidates(&candidates),
                thinking: None,
                collapsed: false,
            });
            self.scroll_to_bottom();
            return None;
        }

        let selection = match select_fork_candidate(&candidates, args) {
            Ok(selection) => selection,
            Err(message) => {
                self.status_message = Some(message);
                return None;
            }
        };

        let event_tx = self.event_tx.clone();
        let session = Arc::clone(&self.session);
        let agent = Arc::clone(&self.agent);
        let admission = self.session_action_admission.clone();
        let extensions = self.extensions.clone();
        let runtime_cwd = self.cwd.clone();
        let model_provider = self.model_entry.model.provider.clone();
        let model_id = self.model_entry.model.id.clone();
        let (thinking_level, session_id) = if let Ok(guard) = self.session.try_lock() {
            (guard.header.thinking_level.clone(), guard.header.id.clone())
        } else {
            self.status_message = Some("Session busy; try again".to_string());
            return None;
        };

        self.agent_state = AgentState::Processing;
        self.status_message = Some("Forking session...".to_string());

        let runtime_handle = self.runtime_handle.clone();
        runtime_handle.spawn(async move {
            let cx = asupersync::Cx::for_request();
            if let Some(manager) = extensions.clone() {
                let cancelled = manager
                    .dispatch_cancellable_event(
                        crate::extensions::ExtensionEventName::SessionBeforeFork,
                        Some(json!({
                            "entryId": selection.id.clone(),
                            "summary": selection.summary.clone(),
                            "sessionId": session_id.clone(),
                        })),
                        EXTENSION_EVENT_TIMEOUT_MS,
                    )
                    .await
                    .unwrap_or(false);
                if cancelled {
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &cx,
                        PiMsg::System("Fork cancelled by extension".to_string()),
                    )
                    .await;
                    return;
                }
            }

            let (fork_plan, session_dir, source_id) = {
                let guard = match OwnedMutexGuard::lock(Arc::clone(&session), &cx).await {
                    Ok(guard) => guard,
                    Err(err) => {
                        let _ = crate::interactive::enqueue_pi_event(
                            &event_tx,
                            &cx,
                            PiMsg::AgentError(format!("Failed to lock session: {err}")),
                        )
                        .await;
                        return;
                    }
                };
                let fork_plan = match guard.plan_fork_from_user_message(&selection.id) {
                    Ok(plan) => plan,
                    Err(err) => {
                        let _ = crate::interactive::enqueue_pi_event(
                            &event_tx,
                            &cx,
                            PiMsg::AgentError(format!("Failed to build fork: {err}")),
                        )
                        .await;
                        return;
                    }
                };
                let session_dir = guard.session_dir.clone();
                let source_id = guard.header.id.clone();
                drop(guard);
                (fork_plan, session_dir, source_id)
            };

            let selected_text = fork_plan.selected_text.clone();
            let selected_content = fork_plan.selected_content.clone();

            let mut new_session = Session::create_with_dir(session_dir);
            new_session.header.provider = Some(model_provider);
            new_session.header.model_id = Some(model_id);
            new_session.header.thinking_level = thinking_level;
            new_session.init_from_fork_plan(fork_plan);
            if let Err(err) = crate::plan::inherit_fork_checkpoint(&mut new_session, &source_id) {
                let _ = crate::interactive::enqueue_pi_event(
                    &event_tx,
                    &cx,
                    PiMsg::AgentError(format!("Failed to inherit fork plan: {err}")),
                )
                .await;
                return;
            }
            if let Err(err) =
                crate::session_workdir::check_session_workdir(&new_session, &runtime_cwd)
            {
                let _ = crate::interactive::enqueue_pi_event(
                    &event_tx,
                    &cx,
                    PiMsg::AgentError(format!("Failed to fork session: {err}")),
                )
                .await;
                return;
            }
            let new_session_id = new_session.header.id.clone();

            // A fork retains all prior spend, including sibling and side
            // requests absent from the selected transcript branch.
            let prepared = agent
                .try_lock()
                .map_err(|_| "Agent busy; fork was not saved".to_string())
                .and_then(|agent| {
                    if !agent.shared_tools().snapshot().builtins_disabled() {
                        crate::plan::startup_plan_mode(&new_session)
                            .map_err(|err| format!("Failed to inherit fork plan: {err}"))?;
                    }
                    Ok(agent.cost_budget().cloned())
                });
            let fork_budget = match prepared {
                Ok(budget) => budget,
                Err(error) => {
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &cx,
                        PiMsg::AgentError(error),
                    )
                    .await;
                    return;
                }
            };
            if let Some(budget) = &fork_budget
                && let Err(error) = budget.checkpoint(&mut new_session)
            {
                let _ = crate::interactive::enqueue_pi_event(
                    &event_tx,
                    &cx,
                    PiMsg::AgentError(format!("Failed to retain fork model spend: {error}")),
                )
                .await;
                return;
            }
            if let Err(err) = new_session.save().await {
                let _ = crate::interactive::enqueue_pi_event(
                    &event_tx,
                    &asupersync::Cx::current().unwrap_or_else(asupersync::Cx::for_request),
                    PiMsg::AgentError(format!("Failed to save fork: {err}")),
                )
                .await;
                return;
            }

            let messages_for_agent = new_session.to_messages_for_current_path();
            let (messages, usage) = conversation_from_session(&new_session);
            let branch_anchor = new_session.leaf_id().map(str::to_string);
            let service_warning = match Self::try_install_session(
                &session,
                &agent,
                &admission,
                new_session,
                messages_for_agent,
                None,
                true,
            )
            .await
            {
                Ok(warning) => warning,
                Err(err) => {
                    let _ = crate::interactive::enqueue_pi_event(
                        &event_tx,
                        &cx,
                        PiMsg::AgentError(err.to_string()),
                    )
                    .await;
                    return;
                }
            };

            let _ = crate::interactive::enqueue_pi_event(
                &event_tx,
                &asupersync::Cx::current().unwrap_or_else(asupersync::Cx::for_request),
                PiMsg::ConversationReset {
                    session_id: new_session_id.clone(),
                    messages,
                    usage,
                    status: Some(format!("Forked new session from {}", selection.summary)),
                },
            )
            .await;

            if let Some(message) = service_warning {
                let _ = crate::interactive::enqueue_pi_event(
                    &event_tx,
                    &cx,
                    PiMsg::SessionSystemNote {
                        owner_session_id: new_session_id.clone(),
                        message,
                    },
                )
                .await;
            }

            let _ = crate::interactive::enqueue_pi_event(
                &event_tx,
                &asupersync::Cx::current().unwrap_or_else(asupersync::Cx::for_request),
                match selected_content {
                    Some(content) => PiMsg::RestoreForkInput {
                        owner_session_id: new_session_id.clone(),
                        branch_anchor,
                        text: selected_text,
                        content,
                    },
                    None => PiMsg::SetEditorText {
                        owner_session_id: new_session_id.clone(),
                        text: selected_text,
                    },
                },
            )
            .await;

            if let Some(manager) = extensions {
                let _ = manager
                    .dispatch_event(
                        crate::extensions::ExtensionEventName::SessionFork,
                        Some(json!({
                            "entryId": selection.id,
                            "summary": selection.summary,
                            "sessionId": session_id,
                            "newSessionId": new_session_id,
                        })),
                    )
                    .await;
            }
        });
        None
    }
}

#[allow(clippy::too_many_lines)]
fn build_tree_selector_rows(
    session: &Session,
    user_only: bool,
    show_all: bool,
    current_leaf_id: Option<&str>,
) -> (Vec<TreeSelectorRow>, HashMap<String, Option<String>>) {
    const fn is_settings_entry(entry: &SessionEntry) -> bool {
        matches!(
            entry,
            SessionEntry::Label(_)
                | SessionEntry::Custom(_)
                | SessionEntry::ModelChange(_)
                | SessionEntry::ThinkingLevelChange(_)
        )
    }

    const fn entry_is_user_message(entry: &SessionEntry) -> bool {
        match entry {
            SessionEntry::Message(message_entry) => {
                matches!(message_entry.message, SessionMessage::User { .. })
            }
            _ => false,
        }
    }

    const fn entry_is_visible(entry: &SessionEntry, user_only: bool, show_all: bool) -> bool {
        if user_only {
            return entry_is_user_message(entry);
        }
        if show_all {
            return true;
        }
        !is_settings_entry(entry)
    }

    fn extract_user_text(content: &UserContent) -> Option<String> {
        match content {
            UserContent::Text(text) => Some(text.clone()),
            UserContent::Blocks(blocks) => {
                let mut out = String::new();
                for block in blocks {
                    if let ContentBlock::Text(t) = block {
                        out.push_str(&t.text);
                    }
                }
                if out.trim().is_empty() {
                    None
                } else {
                    Some(out)
                }
            }
        }
    }

    fn truncate_inline(text: &str, max: usize) -> String {
        use unicode_width::UnicodeWidthChar;
        if max == 0 {
            return String::new();
        }
        let mut out = String::with_capacity(max);
        let mut current_width = 0;
        for c in text.chars() {
            let c = if c == '\n' { ' ' } else { c };
            let w = c.width().unwrap_or(0);
            if current_width + w > max {
                while current_width > max.saturating_sub(1) {
                    if let Some(last) = out.pop() {
                        current_width -= last.width().unwrap_or(0);
                    } else {
                        break;
                    }
                }
                out.push('…');
                return out;
            }
            out.push(c);
            current_width += w;
        }
        out
    }

    fn describe_entry(entry: &SessionEntry) -> (String, Option<String>) {
        match entry {
            SessionEntry::Message(message_entry) => match &message_entry.message {
                SessionMessage::User { content, .. } => {
                    let text = extract_user_text(content).unwrap_or_default();
                    let preview = truncate_inline(text.trim(), 60);
                    (format!("user: \"{preview}\""), Some(text))
                }
                SessionMessage::Custom {
                    custom_type,
                    content,
                    ..
                } => {
                    let preview = truncate_inline(content.trim(), 60);
                    (
                        format!("custom:{custom_type}: \"{preview}\""),
                        Some(content.clone()),
                    )
                }
                SessionMessage::Assistant { message } => {
                    let (text, _) = assistant_content_to_text(&message.content);
                    let preview = truncate_inline(text.trim(), 60);
                    if preview.is_empty() {
                        ("assistant".to_string(), None)
                    } else {
                        (format!("assistant: \"{preview}\""), None)
                    }
                }
                SessionMessage::ToolResult { tool_name, .. } => {
                    (format!("tool_result: {tool_name}"), None)
                }
                SessionMessage::BashExecution { command, .. } => (format!("bash: {command}"), None),
                SessionMessage::BranchSummary { .. } => ("branch_summary".to_string(), None),
                SessionMessage::CompactionSummary { .. } => {
                    ("compaction_summary".to_string(), None)
                }
            },
            SessionEntry::Compaction(entry) => (
                format!("[compaction: {} tokens]", entry.tokens_before),
                None,
            ),
            SessionEntry::BranchSummary(_entry) => ("[branch_summary]".to_string(), None),
            SessionEntry::ModelChange(entry) => (
                format!("[model: {}/{}]", entry.provider, entry.model_id),
                None,
            ),
            SessionEntry::ThinkingLevelChange(entry) => {
                (format!("[thinking: {}]", entry.thinking_level), None)
            }
            SessionEntry::Label(entry) => (
                format!(
                    "[label: {} -> {}]",
                    entry.target_id,
                    entry.label.as_deref().unwrap_or("(cleared)")
                ),
                None,
            ),
            SessionEntry::SessionInfo(entry) => (
                format!(
                    "[session_info: {}]",
                    entry.name.as_deref().unwrap_or("(unnamed)")
                ),
                None,
            ),
            SessionEntry::Custom(entry) => (format!("[custom: {}]", entry.custom_type), None),
        }
    }

    #[derive(Debug, Clone)]
    struct DisplayNode {
        id: String,
        parent_id: Option<String>,
        text: String,
        resubmit_text: Option<String>,
        children: Vec<Self>,
    }

    fn build_display_nodes(
        id: &str,
        session: &Session,
        entry_index_by_id: &HashMap<String, usize>,
        children_by_parent: &HashMap<Option<String>, Vec<String>>,
        labels_by_target: &HashMap<String, String>,
        user_only: bool,
        show_all: bool,
    ) -> Vec<DisplayNode> {
        let Some(&idx) = entry_index_by_id.get(id) else {
            return Vec::new();
        };
        let Some(entry) = session.entries.get(idx) else {
            return Vec::new();
        };
        let is_visible = entry_is_visible(entry, user_only, show_all);

        let mut children_out = Vec::new();
        let child_ids = children_by_parent
            .get(&Some(id.to_string()))
            .cloned()
            .unwrap_or_default();
        for child_id in child_ids {
            children_out.extend(build_display_nodes(
                &child_id,
                session,
                entry_index_by_id,
                children_by_parent,
                labels_by_target,
                user_only,
                show_all,
            ));
        }

        if !is_visible {
            return children_out;
        }

        let (mut text, resubmit_text) = describe_entry(entry);
        if let Some(label) = labels_by_target.get(id) {
            let _ = write!(text, " [{label}]");
        }

        vec![DisplayNode {
            id: id.to_string(),
            parent_id: entry.base().parent_id.clone(),
            text,
            resubmit_text,
            children: children_out,
        }]
    }

    fn flatten_display_nodes(
        nodes: &[DisplayNode],
        prefix: &mut Vec<bool>,
        out: &mut Vec<TreeSelectorRow>,
        current_leaf_id: Option<&str>,
    ) {
        for (idx, node) in nodes.iter().enumerate() {
            let is_last = idx + 1 == nodes.len();

            let mut line = String::new();
            for has_more in prefix.iter().copied() {
                if has_more {
                    line.push_str("│  ");
                } else {
                    line.push_str("   ");
                }
            }
            line.push_str(if is_last { "└─ " } else { "├─ " });
            line.push_str(&node.text);

            if current_leaf_id.is_some_and(|leaf| leaf == node.id) {
                line.push_str(" ← active");
            }

            out.push(TreeSelectorRow {
                id: node.id.clone(),
                parent_id: node.parent_id.clone(),
                display: line,
                resubmit_text: node.resubmit_text.clone(),
            });

            prefix.push(!is_last);
            flatten_display_nodes(&node.children, prefix, out, current_leaf_id);
            prefix.pop();
        }
    }

    let mut parent_by_id: HashMap<String, Option<String>> = HashMap::new();
    let mut timestamp_by_id: HashMap<String, String> = HashMap::new();
    let mut entry_index_by_id: HashMap<String, usize> = HashMap::new();
    let mut children_by_parent: HashMap<Option<String>, Vec<String>> = HashMap::new();
    let mut labels_by_target: HashMap<String, String> = HashMap::new();

    for (idx, entry) in session.entries.iter().enumerate() {
        let Some(id) = entry.base_id().cloned() else {
            continue;
        };
        entry_index_by_id.insert(id.clone(), idx);
        parent_by_id.insert(id.clone(), entry.base().parent_id.clone());
        timestamp_by_id.insert(id.clone(), entry.base().timestamp.clone());

        children_by_parent
            .entry(entry.base().parent_id.clone())
            .or_default()
            .push(id.clone());

        if let SessionEntry::Label(label_entry) = entry {
            if let Some(label) = &label_entry.label {
                labels_by_target.insert(label_entry.target_id.clone(), label.clone());
            } else {
                labels_by_target.remove(&label_entry.target_id);
            }
        }
    }

    // Sort children by timestamp (oldest first).
    for children in children_by_parent.values_mut() {
        children.sort_by(|a, b| {
            let ta = timestamp_by_id
                .get(a)
                .map(String::as_str)
                .unwrap_or_default();
            let tb = timestamp_by_id
                .get(b)
                .map(String::as_str)
                .unwrap_or_default();
            ta.cmp(tb)
        });
    }

    let roots = children_by_parent.get(&None).cloned().unwrap_or_default();
    let mut display_roots = Vec::new();
    for root_id in roots {
        display_roots.extend(build_display_nodes(
            &root_id,
            session,
            &entry_index_by_id,
            &children_by_parent,
            &labels_by_target,
            user_only,
            show_all,
        ));
    }

    let mut rows = Vec::new();
    flatten_display_nodes(&display_roots, &mut Vec::new(), &mut rows, current_leaf_id);

    (rows, parent_by_id)
}

pub(super) fn collect_tree_branch_entries(
    session: &Session,
    old_leaf_id: Option<&str>,
    target_leaf_id: Option<&str>,
) -> (Vec<SessionEntry>, String) {
    let Some(old_leaf_id) = old_leaf_id else {
        return (Vec::new(), "root".to_string());
    };

    let common_ancestor_id: Option<String> = target_leaf_id.and_then(|target_id| {
        let old_path = session.get_path_to_entry(old_leaf_id);
        let target_path = session.get_path_to_entry(target_id);
        let mut lca: Option<String> = None;
        for (a, b) in old_path.iter().zip(target_path.iter()) {
            if a == b {
                lca = Some(a.clone());
            } else {
                break;
            }
        }
        lca
    });

    let mut entries_rev: Vec<SessionEntry> = Vec::new();
    let mut current = Some(old_leaf_id.to_string());
    let mut boundary_id: Option<String> = None;

    while let Some(id) = current.clone() {
        if common_ancestor_id
            .as_ref()
            .is_some_and(|ancestor| ancestor == &id)
        {
            boundary_id = Some(id);
            break;
        }

        let Some(entry) = session.get_entry(&id).cloned() else {
            break;
        };

        if matches!(entry, SessionEntry::Compaction(_)) {
            boundary_id = Some(id);
            entries_rev.push(entry);
            break;
        }

        current.clone_from(&entry.base().parent_id);
        entries_rev.push(entry);
        if current.is_none() {
            boundary_id = Some("root".to_string());
            break;
        }
    }

    entries_rev.reverse();

    let boundary = boundary_id
        .or(common_ancestor_id)
        .unwrap_or_else(|| "root".to_string());
    (entries_rev, boundary)
}

pub(super) fn view_tree_ui(tree_ui: &TreeUiState, styles: &TuiStyles) -> String {
    match tree_ui {
        TreeUiState::Selector(state) => view_tree_selector(state, styles),
        TreeUiState::SummaryPrompt(state) => view_tree_summary_prompt(state, styles),
        TreeUiState::CustomPrompt(state) => view_tree_custom_prompt(state, styles),
    }
}

fn view_tree_selector(state: &TreeSelectorState, styles: &TuiStyles) -> String {
    let mut out = String::new();
    let title = state
        .label
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("Session Tree");
    let _ = writeln!(out, "  {}", styles.title.render(title));

    let filters = format!(
        "  Filters: user-only={}  show-all={}",
        if state.user_only { "on" } else { "off" },
        if state.show_all { "on" } else { "off" }
    );
    let _ = writeln!(out, "{}", styles.muted.render(&filters));
    out.push('\n');

    if state.rows.is_empty() {
        let _ = writeln!(out, "  {}", styles.muted_italic.render("(no entries)"));
    } else {
        let start = state.scroll.min(state.rows.len().saturating_sub(1));
        let end = (start + state.max_visible_lines).min(state.rows.len());

        for (idx, row) in state.rows.iter().enumerate().take(end).skip(start) {
            let prefix = if idx == state.selected { ">" } else { " " };
            let rendered = if idx == state.selected {
                styles.selection.render(&row.display)
            } else {
                row.display.clone()
            };
            let _ = writeln!(out, "{prefix} {rendered}");
        }
    }

    out.push('\n');
    let _ = writeln!(
        out,
        "  {}",
        styles.muted.render(
            "↑/↓: navigate  Enter: select  Esc: cancel  Ctrl+U: user-only  Ctrl+O: show-all"
        )
    );
    out
}

fn view_tree_summary_prompt(state: &TreeSummaryPromptState, styles: &TuiStyles) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "  {}", styles.title.render("Branch Summary"));
    out.push('\n');

    if !state.pending.api_key_present {
        let _ = writeln!(
            out,
            "  {}",
            styles.warning.render(
                "Note: no API key configured; summarize options will behave like no summary."
            )
        );
        out.push('\n');
    }

    let options = TreeSummaryChoice::all();
    for (idx, opt) in options.iter().enumerate() {
        let prefix = if idx == state.selected { ">" } else { " " };
        let label = opt.label();
        let rendered = if idx == state.selected {
            styles.selection.render(label)
        } else {
            label.to_string()
        };
        let _ = writeln!(out, "  {prefix} {rendered}");
    }

    out.push('\n');
    let _ = writeln!(
        out,
        "  {}",
        styles
            .muted
            .render("↑/↓: choose  Enter: confirm  Esc: cancel")
    );
    out
}

fn view_tree_custom_prompt(state: &TreeCustomPromptState, styles: &TuiStyles) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "  {}", styles.title.render("Custom Summary Prompt"));
    out.push('\n');

    let _ = writeln!(
        out,
        "  {}",
        styles
            .muted
            .render("Type extra instructions to guide the summary. Enter: run  Esc: back")
    );
    out.push('\n');

    let shown = if state.instructions.is_empty() {
        "(empty)".to_string()
    } else {
        state.instructions.clone()
    };
    let _ = writeln!(out, "  {}", styles.accent.render(&shown));
    out
}

#[cfg(test)]
mod fork_selection_tests {
    use super::{ForkCandidate, select_fork_candidate};

    fn candidates() -> Vec<ForkCandidate> {
        ["abc123", "abd456", "zzz789"]
            .into_iter()
            .map(|id| ForkCandidate {
                id: id.to_string(),
                summary: format!("message {id}"),
            })
            .collect()
    }

    #[test]
    fn empty_args_pick_the_latest_and_indices_are_one_based() {
        let candidates = candidates();
        assert_eq!(select_fork_candidate(&candidates, "").unwrap().id, "zzz789");
        assert_eq!(
            select_fork_candidate(&candidates, "1").unwrap().id,
            "abc123"
        );
        assert_eq!(
            select_fork_candidate(&candidates, "0").unwrap_err(),
            "Invalid index: 0 (1-3)"
        );
        assert_eq!(
            select_fork_candidate(&candidates, "4").unwrap_err(),
            "Invalid index: 4 (1-3)"
        );
    }

    #[test]
    fn id_prefixes_must_be_unique() {
        let candidates = candidates();
        assert_eq!(
            select_fork_candidate(&candidates, "abd").unwrap().id,
            "abd456"
        );
        assert_eq!(
            select_fork_candidate(&candidates, "ab").unwrap_err(),
            "Ambiguous id \"ab\" (matches 2)"
        );
        assert_eq!(
            select_fork_candidate(&candidates, "nope").unwrap_err(),
            "No user message id matches \"nope\""
        );
        assert_eq!(
            select_fork_candidate(&[], "").unwrap_err(),
            "No user messages to fork from"
        );
    }
}
