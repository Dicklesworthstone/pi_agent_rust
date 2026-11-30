//! Invocation-owned goal control, scoped progress and native input recovery.
//!
//! The terminal never borrows the goal driver's inner turn or installs a
//! maintenance barrier in it. Pause belongs to the whole goal, including the
//! gaps between prompts. Recovered input requires an explicit user submission.

use super::{
    AgentUiState, Cmd, EntryRole, PiFtuiModel, PiFtuiMsg, PiMsg, Receiver, RecvTimeoutError,
    Sender, StopSignal, SubId, Subscription, SubscriptionSender, TurnAbortSlot, TurnControlSlot,
    UiCommand,
};
use crate::error::{Error, Result};
use crate::goal::GoalControl;
use crate::model::{ContentBlock, UserContent};
use crate::session_control::{PendingInput, SessionControlHandle};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const SUB_ID: SubId = 0x5049_474f; // "PIGO"

/// A message belongs to one invocation even after its native prompt ends.
#[derive(Debug)]
pub enum Event {
    Message {
        invocation: uuid::Uuid,
        owner_session_id: String,
        message: PiMsg,
    },
    Pending(RestoredInput),
}

pub(super) type EventReceiver = Arc<Mutex<Option<Receiver<Event>>>>;

pub(super) struct EventSubscription(pub EventReceiver);

impl Subscription<PiFtuiMsg> for EventSubscription {
    fn id(&self) -> SubId {
        SUB_ID
    }

    #[allow(clippy::result_large_err)]
    fn run(&self, sender: SubscriptionSender<PiFtuiMsg>, stop: StopSignal) {
        let Some(receiver) = self.0.lock().ok().and_then(|mut slot| slot.take()) else {
            return;
        };
        while !stop.is_stopped() {
            match receiver.recv_timeout(super::AGENT_EVENT_POLL) {
                Ok(event) => {
                    if sender.send(PiFtuiMsg::Goal(event)).is_err() {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

#[derive(Default, Debug)]
struct ControlState {
    control: Option<GoalControl>,
    paused: bool,
    finished: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Invocation {
    id: uuid::Uuid,
    owner_session_id: String,
    branch_anchor: Option<String>,
    state: Arc<Mutex<ControlState>>,
    sender: Sender<Event>,
}

impl Invocation {
    pub(super) fn pause(&self) -> bool {
        let control = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.finished || state.paused {
                return false;
            }
            state.paused = true;
            state.control.clone()
        };
        // Native abort can wake event callbacks. No terminal/display mutex
        // may be held across this call.
        if let Some(control) = control {
            control.pause();
        }
        true
    }

    fn publish(&self, control: GoalControl) {
        let pause = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pause = state.paused || state.finished || state.control.is_some();
            if !state.finished && state.control.is_none() {
                state.control = Some(control.clone());
            }
            pause
        };
        if pause {
            control.pause();
        }
    }

    fn accepting_control(&self) -> Result<GoalControl> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.paused || state.finished {
            return Err(Error::validation(
                "[GOAL_INPUT_CLOSED] goal is paused or finished; input was not sent",
            ));
        }
        state.control.clone().ok_or_else(|| {
            Error::validation("[GOAL_INPUT_IDLE] goal is starting; input was not sent")
        })
    }

    pub(super) fn send(&self, message: PiMsg) -> std::result::Result<(), ()> {
        self.sender
            .send(Event::Message {
                invocation: self.id,
                owner_session_id: self.owner_session_id.clone(),
                message,
            })
            .map_err(|_| ())
    }

    fn return_pending(&self, pending: Vec<PendingInput>) {
        if !pending.is_empty() {
            let _ = self.sender.send(Event::Pending(RestoredInput::new(
                self.id,
                self.owner_session_id.clone(),
                self.branch_anchor.clone(),
                pending,
            )));
        }
    }

    fn take_pending(&self) -> Vec<PendingInput> {
        let control = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .control
            .clone();
        control.map_or_else(Vec::new, |control| control.take_pending())
    }
}

/// Publication and shutdown share the runtime fence. Retirement checks the
/// invocation identity so a late owner cannot clear a newer goal's control.
struct Binding {
    invocation: Invocation,
    slot: TurnControlSlot,
}

impl Binding {
    fn new(
        slot: &TurnControlSlot,
        sender: &Sender<Event>,
        owner_session_id: String,
        branch_anchor: Option<String>,
    ) -> Self {
        let invocation = Invocation {
            id: uuid::Uuid::new_v4(),
            owner_session_id,
            branch_anchor,
            state: Arc::default(),
            sender: sender.clone(),
        };
        let (closed, previous) = {
            let mut state = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.last_goal = Some(invocation.id);
            (state.closed, state.goal.replace(invocation.clone()))
        };
        if let Some(previous) = previous {
            previous.pause();
        }
        if closed {
            invocation.pause();
        }
        Self {
            invocation,
            slot: Arc::clone(slot),
        }
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.invocation.pause();
        let pending = self.invocation.take_pending();
        self.invocation
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finished = true;
        {
            let mut slot = self
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot
                .goal
                .as_ref()
                .is_some_and(|goal| goal.id == self.invocation.id)
            {
                slot.goal = None;
            }
        }
        self.invocation.return_pending(pending);
    }
}

pub(super) async fn run(
    handle: &mut crate::sdk::AgentSessionHandle,
    args: &str,
    slot: &TurnControlSlot,
    sender: &Sender<Event>,
    agent_tx: &Sender<PiMsg>,
) {
    let origin = handle
        .with_session(|session| {
            (
                session.header.id.clone(),
                session.leaf_id().map(str::to_string),
            )
        })
        .await;
    let (owner, branch) = match origin {
        Ok(origin) => origin,
        Err(error) => {
            let _ = agent_tx.send(PiMsg::AgentError(format!("goal: {error}")));
            return;
        }
    };
    let binding = Binding::new(slot, sender, owner, branch);
    let progress = super::workspace_commands::goal_progress::Observation::attach_to_goal(
        handle.listeners(),
        binding.invocation.clone(),
    );
    let publish_progress = progress.control_publisher();
    let publish = binding.invocation.clone();
    let recover = binding.invocation.clone();
    let result = Box::pin(crate::goal::terminal::run_with_control_and_pending(
        handle,
        args,
        move |control| {
            publish.publish(control.clone());
            publish_progress(control);
        },
        move |pending| recover.return_pending(pending),
    ))
    .await;
    let invocation = binding.invocation.clone();
    // Retire before the final display events; their receiver can immediately
    // restore pending input without waiting for another terminal tick.
    drop(binding);
    progress.finish();
    let message = match result {
        Ok(text) => PiMsg::System(text),
        Err(error) => PiMsg::AgentError(format!("goal: {error}")),
    };
    let _ = invocation.send(message);
}

/// One-use transfer. Clones share ownership instead of copying user payloads;
/// Debug/command equality never inspect private text or attachment contents.
#[derive(Clone)]
pub struct RestoredInput {
    id: uuid::Uuid,
    source_invocation: uuid::Uuid,
    owner_session_id: String,
    branch_anchor: Option<String>,
    pending: Arc<Mutex<Vec<PendingInput>>>,
    editable_fork: bool,
    compaction: Option<RestoredCompaction>,
    following: Arc<Mutex<VecDeque<Self>>>,
    claimed: Arc<AtomicBool>,
    abort: crate::agent::AbortHandle,
}

#[derive(Clone)]
struct RestoredCompaction {
    command: String,
    instructions: Option<String>,
    mode: super::ManualCompactionMode,
    request: super::CompactionRequest,
}

impl std::fmt::Debug for RestoredInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestoredInput")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl PartialEq for RestoredInput {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Eq for RestoredInput {}

impl RestoredInput {
    fn new(
        source_invocation: uuid::Uuid,
        owner: String,
        branch: Option<String>,
        pending: Vec<PendingInput>,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            source_invocation,
            owner_session_id: owner,
            branch_anchor: branch,
            pending: Arc::new(Mutex::new(pending)),
            editable_fork: false,
            compaction: None,
            following: Arc::default(),
            claimed: Arc::default(),
            abort: crate::agent::AbortHandle::new().0,
        }
    }

    pub(super) fn for_turn(
        owner: String,
        branch: Option<String>,
        pending: Vec<PendingInput>,
    ) -> Self {
        Self::new(uuid::Uuid::new_v4(), owner, branch, pending)
    }

    pub(super) fn for_fork(
        owner: String,
        branch: Option<String>,
        text: String,
        content: Vec<ContentBlock>,
    ) -> Result<Self> {
        crate::agent::AgentSession::validate_user_content_blocks(&content)?;
        let mut request = Self::for_turn(
            owner,
            branch,
            vec![PendingInput::prepared_initial(
                UserContent::Blocks(content),
                text,
            )],
        );
        request.editable_fork = true;
        Ok(request)
    }

    fn edited_fork(&self, text: &str) -> Result<Self> {
        if self.claimed.load(Ordering::Acquire) {
            return Err(Error::validation("This fork input was already submitted"));
        }
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let [original] = pending.as_slice() else {
            return Err(Error::validation("The fork draft is no longer available"));
        };
        let UserContent::Blocks(content) = &original.content else {
            return Err(Error::validation("The fork draft has no structured input"));
        };
        Self::for_fork(
            self.owner_session_id.clone(),
            self.branch_anchor.clone(),
            text.to_string(),
            crate::session::edit_fork_content(content, &original.text, text),
        )
    }

    /// Keep a maintenance command between its original native batches.
    /// Each step is reviewed and explicitly submitted; the command is never
    /// converted into provider-visible text or automatically replayed.
    pub(super) fn for_compaction(
        owner: String,
        branch: Option<String>,
        before: Vec<PendingInput>,
        command: String,
        instructions: Option<String>,
        mode: super::ManualCompactionMode,
        after: Vec<PendingInput>,
    ) -> Self {
        let mut steps = VecDeque::new();
        if !before.is_empty() {
            steps.push_back(Self::for_turn(owner.clone(), branch.clone(), before));
        }
        let mut maintenance = Self::for_turn(owner.clone(), branch.clone(), Vec::new());
        maintenance.compaction = Some(RestoredCompaction {
            command,
            instructions,
            mode,
            request: super::CompactionRequest::new(owner.clone()),
        });
        steps.push_back(maintenance);
        if !after.is_empty() {
            steps.push_back(Self::for_turn(owner, branch, after));
        }
        let first = steps
            .pop_front()
            .expect("compaction recovery has a command");
        *first
            .following
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = steps;
        first
    }

    pub(super) fn id(&self) -> uuid::Uuid {
        self.id
    }

    pub(super) fn abort_handle(&self) -> crate::agent::AbortHandle {
        self.compaction
            .as_ref()
            .map_or_else(|| self.abort.clone(), |step| step.request.abort.clone())
    }

    #[cfg(test)]
    pub(super) fn owner_session_id(&self) -> &str {
        &self.owner_session_id
    }

    pub(super) fn text(&self) -> String {
        if let Some(compaction) = &self.compaction {
            return compaction.command.clone();
        }
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|input| input.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

pub(super) struct Draft {
    request: RestoredInput,
    text: String,
}

impl PiFtuiModel {
    pub(super) fn has_fork_draft(&self) -> bool {
        self.goal_draft
            .as_ref()
            .is_some_and(|draft| draft.request.editable_fork)
    }

    /// Park native fork content before another editor owner replaces it.
    /// Called while the ordinary composer still owns its text, never after
    /// a login prompt or response card has taken over the editor.
    pub(super) fn park_fork_draft(&mut self) {
        if self
            .goal_draft
            .as_ref()
            .is_some_and(|draft| draft.request.editable_fork)
            && let Some(draft) = self.goal_draft.take()
        {
            let request = draft
                .request
                .edited_fork(&self.input.text())
                .unwrap_or(draft.request);
            self.pending_goal_inputs.push_front(request);
            self.input.set_text("");
        }
    }

    pub(super) fn park_goal_draft_for(&mut self, session_id: &str) {
        if self.goal_draft.as_ref().is_some_and(|draft| {
            draft.request.editable_fork && draft.request.owner_session_id != session_id
        }) {
            self.park_fork_draft();
        }
        if self
            .goal_draft
            .as_ref()
            .is_some_and(|draft| draft.request.owner_session_id != session_id)
            && let Some(draft) = self.goal_draft.take()
        {
            if self.input.text() == draft.text {
                self.input.set_text("");
            }
            self.pending_goal_inputs.push_front(draft.request);
        }
    }

    pub(super) fn live_goal(&self) -> Option<Invocation> {
        let goal = self
            .turn_control
            .as_ref()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .goal
            .clone()?;
        (self.displayed_session_id.as_deref() == Some(goal.owner_session_id.as_str()))
            .then_some(goal)
    }

    pub(super) fn abort_goal(&mut self) -> bool {
        if let Some(goal) = self.live_goal() {
            if goal.pause() {
                self.push_entry(EntryRole::System, "Pausing goal...".to_string());
            }
            return true;
        }
        false
    }

    pub(super) fn handle_goal_event(&mut self, event: Event) -> Cmd<PiFtuiMsg> {
        match event {
            Event::Message {
                invocation,
                owner_session_id,
                message,
            } => {
                let current = self.turn_control.as_ref().and_then(|slot| {
                    slot.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .last_goal
                });
                if current == Some(invocation)
                    && self.displayed_session_id.as_deref() == Some(owner_session_id.as_str())
                {
                    return self.handle_agent(message);
                }
            }
            // Keep another session's payload parked; never place it in this
            // session's editor or redirect it into a newer goal invocation.
            Event::Pending(request) => self.pending_goal_inputs.push_back(request),
        }
        Cmd::none()
    }

    fn goal_composer_available(&self) -> bool {
        self.input_active()
            && !self.browser_panel_open()
            && self.active_ask.is_none()
            && self.active_ext.is_none()
            && self.input_card_queue.is_empty()
            && self.login_pending.is_none()
            && self.picker.is_none()
            && !self.custom_overlay_open()
            && !self.settings_pending
            && !self.suspending
    }

    pub(super) fn apply_goal_input_restores(&mut self) {
        if self.goal_draft.is_some()
            || !self.input.is_empty()
            || !self.goal_composer_available()
            || self.state != AgentUiState::Ready
            || self.busy.is_some()
            || self.replaying_input.is_some()
            || self.live_goal().is_some()
        {
            return;
        }
        let Some(index) = self.pending_goal_inputs.iter().position(|request| {
            self.displayed_session_id.as_deref() == Some(request.owner_session_id.as_str())
        }) else {
            return;
        };
        if let Some(request) = self.pending_goal_inputs.remove(index) {
            self.show_goal_draft(request);
        }
    }

    pub(super) fn restore_native_input(&mut self, request: RestoredInput) {
        if self.goal_draft.is_none()
            && self.input.is_empty()
            && self.goal_composer_available()
            && self.displayed_session_id.as_deref() == Some(request.owner_session_id.as_str())
            && self.replaying_input.is_none()
        {
            self.show_goal_draft(request);
        } else {
            self.pending_goal_inputs.push_back(request);
            self.push_entry(
                EntryRole::System,
                "Unsent input is retained. Send or clear the current draft to review it."
                    .to_string(),
            );
        }
    }

    fn show_goal_draft(&mut self, request: RestoredInput) {
        let maintenance = request.compaction.is_some();
        let editable_fork = request.editable_fork;
        let text = request.text();
        self.input.set_text(&text);
        self.goal_draft = Some(Draft { request, text });
        self.detach_edited_history();
        self.autocomplete.close();
        self.push_entry(
            EntryRole::System,
            if maintenance {
                "Restored queued compaction. Review before running; later input remains retained. Ctrl+C clears this recovery."
            } else if editable_fork {
                "Forked message retains its original attachments. Edit the text and send; Ctrl+C clears this draft."
            } else {
                "Restored unsent input with its original attachments. Review before sending; Ctrl+C clears this recovery."
            }
            .to_string(),
        );
    }

    /// Alt+Up restores exact payloads. Existing private/modal editors keep
    /// their keyboard ownership; an unrelated draft is never overwritten.
    pub(super) fn recall_goal_input(&mut self) -> bool {
        if !self.goal_composer_available() {
            return false;
        }
        if let Some(draft) = &self.goal_draft {
            self.input.set_text(&draft.text);
            return true;
        }
        let Some(goal) = self.live_goal() else {
            return false;
        };
        if !self.input.is_empty() {
            self.push_entry(
                EntryRole::System,
                "Clear or send the current draft before restoring queued goal input.".to_string(),
            );
            return true;
        }
        let pending = goal.take_pending();
        if pending.is_empty() {
            self.push_entry(
                EntryRole::System,
                "No queued messages to restore.".to_string(),
            );
        } else {
            self.show_goal_draft(RestoredInput::new(
                goal.id,
                goal.owner_session_id,
                goal.branch_anchor,
                pending,
            ));
        }
        true
    }

    /// `true` means this submission belongs to a recovered native draft.
    /// Never rebuild attachment bytes from files which may since have changed.
    pub(super) fn submit_goal_draft(&mut self) -> bool {
        let Some(draft) = &self.goal_draft else {
            return false;
        };
        if !self.goal_composer_available() {
            return true;
        }
        if self.displayed_session_id.as_deref() != Some(draft.request.owner_session_id.as_str()) {
            self.push_entry(
                EntryRole::Error,
                "This input belongs to another session; return there to send it, or Ctrl+C to clear it.".to_string(),
            );
            return true;
        }
        if self.input.text() != draft.text && !draft.request.editable_fork {
            self.push_entry(
                EntryRole::Error,
                "Recovered input retains prepared attachments. Alt+Up restores the original; Ctrl+C clears it so you can compose a new message.".to_string(),
            );
            return true;
        }
        // Stage edited content independently. A failed admission leaves the
        // original draft and its attachments owned by the composer.
        let fork_owner = draft.request.editable_fork.then(|| draft.request.clone());
        let request = if draft.request.editable_fork {
            match draft.request.edited_fork(&self.input.text()) {
                Ok(request) => request,
                Err(error) => {
                    self.push_entry(EntryRole::Error, error.to_string());
                    return true;
                }
            }
        } else {
            draft.request.clone()
        };
        let display = if request.editable_fork {
            let pending = request
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &pending[0].content {
                UserContent::Blocks(content) => super::prompt_display("", content),
                UserContent::Text(text) => text.clone(),
            }
        } else {
            request.text()
        };
        let replaying = request.clone();
        let maintenance = request.compaction.as_ref().map(|step| step.request.clone());
        let driver_submission = self.live_goal().is_none() && self.state != AgentUiState::Working;
        let result = if let Some(goal) = self.live_goal() {
            if goal.id == request.source_invocation
                && request.compaction.is_none()
                && request
                    .following
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
            {
                goal.accepting_control().and_then(|control| {
                    if request.claimed.load(Ordering::Acquire) {
                        return Err(Error::validation(
                            "This recovered input was already submitted",
                        ));
                    }
                    control.restore_pending(
                        &mut request
                            .pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    )?;
                    request.claimed.store(true, Ordering::Release);
                    Ok(())
                })
            } else {
                Err(Error::validation(
                    "Recovered input belongs to an earlier goal; finish or pause this goal before resubmitting it",
                ))
            }
        } else if self.state == AgentUiState::Working {
            // Only the sequential driver can validate an older input's branch
            // anchor. Do not bypass that check via an unrelated live mailbox.
            Err(Error::validation(
                "Wait for the current turn to finish before resubmitting recovered goal input",
            ))
        } else {
            self.submit_tx
                .as_ref()
                .ok_or_else(|| Error::validation("The agent driver is unavailable"))
                .and_then(|tx| {
                    tx.send(UiCommand::RestoredGoalInput(request))
                        .map_err(|_| Error::validation("The agent driver is unavailable"))
                })
        };
        match result {
            Ok(()) => {
                if let Some(owner) = fork_owner {
                    owner.claimed.store(true, Ordering::Release);
                }
                let text = self.input.text();
                self.goal_draft = None;
                self.record_history(&text);
                self.push_entry(EntryRole::User, display);
                self.input.set_text("");
                self.autocomplete.close();
                if driver_submission {
                    self.compaction_request = maintenance;
                    self.replaying_input = Some(replaying);
                    self.begin_busy("Sending retained input (Escape to cancel) ...");
                }
            }
            Err(error) => self.push_entry(EntryRole::Error, error.to_string()),
        }
        true
    }

    pub(super) fn goal_display_pending(&self) -> bool {
        self.turn_control.as_ref().is_some_and(|slot| {
            slot.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .last_goal
                .is_some()
        })
    }

    pub(super) fn submit_goal_content(
        &mut self,
        goal: &Invocation,
        content: UserContent,
        source: &str,
        follow_up: bool,
    ) {
        let result = goal.accepting_control().and_then(|control| {
            if follow_up {
                control.follow_up_with_content(&content, source)
            } else {
                control.steer_with_content(&content, source)
            }
        });
        match result {
            Ok(_) => {
                self.record_history(source);
                self.input.set_text("");
                self.autocomplete.close();
                self.scroll_from_tail = 0;
                let lane = if follow_up { "follow-up" } else { "steer" };
                self.push_entry(EntryRole::User, format!("({lane}) {source}"));
            }
            Err(error) => self.push_entry(EntryRole::Error, error.to_string()),
        }
    }
}

/// Declared before the native turn so cancellation drops that turn before
/// reclaiming its mailbox. A dropped driver cannot discard its unclaimed
/// tail, and a completed/claimed item never becomes an invented retry.
struct ReplayRecovery<'a> {
    request: RestoredInput,
    events: &'a Sender<Event>,
    agent_tx: &'a Sender<PiMsg>,
    first: Option<PendingInput>,
    control: Option<SessionControlHandle>,
    compaction: Option<RestoredCompaction>,
}

impl Drop for ReplayRecovery<'_> {
    fn drop(&mut self) {
        let mut pending = std::mem::take(
            &mut *self
                .request
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if let Some(control) = &self.control {
            control.abort();
            pending.extend(control.take_pending());
        }
        let initial_not_handed_off = self
            .control
            .as_ref()
            .is_none_or(|control| !control.initial_input_handed_off());
        if initial_not_handed_off && let Some(first) = self.first.take() {
            // Startup may fail or be dropped before the SDK transfers the
            // first payload to native input hooks. Return it ahead of its
            // unclaimed tail; a dispatched input must never be replayed just
            // because its hook, provider or final save later failed.
            pending.insert(0, first);
        }
        let mut following = std::mem::take(
            &mut *self
                .request
                .following
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let next = if !pending.is_empty() || self.compaction.is_some() {
            // Only the selected, still-unsent fork message is editable.
            // Queued tails keep their ordinary native recovery semantics.
            let editable_fork = self.request.editable_fork
                && initial_not_handed_off
                && matches!(
                    pending.as_slice(),
                    [PendingInput {
                        content: UserContent::Blocks(_),
                        ..
                    }]
                );
            let mut next = RestoredInput::new(
                self.request.source_invocation,
                self.request.owner_session_id.clone(),
                self.request.branch_anchor.clone(),
                pending,
            );
            next.editable_fork = editable_fork;
            next.compaction = self.compaction.take().map(|mut step| {
                // A reviewed retry gets a fresh cancellation identity. An
                // old completion or Escape clone cannot control the next try.
                step.request = super::CompactionRequest::new(next.owner_session_id.clone());
                step
            });
            Some(next)
        } else {
            following.pop_front()
        };
        if let Some(next) = next {
            next.following
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(following);
            // Never refill a consumed command: a stale command clone must
            // not acquire authority over a recovered tail or maintenance step.
            let _ = self.events.send(Event::Pending(next));
        }
        // Completion follows every native lifecycle event on the same FIFO.
        // The separate recovery channel may arrive first and is parked by UI.
        let _ = self.agent_tx.send(PiMsg::PreparedInputFinished {
            request_id: self.request.id,
        });
    }
}

/// Explicit resubmission starts one ordinary native turn, using the original
/// prepared payload and author text. It cannot restart a goal or replay a
/// delivered input. Any unclaimed tail returns through the same typed channel.
pub(super) async fn run_restored(
    handle: &mut crate::sdk::AgentSessionHandle,
    request: RestoredInput,
    agent_tx: &Sender<PiMsg>,
    events: &Sender<Event>,
    controls: &TurnControlSlot,
    aborts: TurnAbortSlot,
) {
    if request.claimed.swap(true, Ordering::AcqRel) {
        return;
    }
    let compaction = request.compaction.clone();
    let mut recovery = ReplayRecovery {
        request,
        events,
        agent_tx,
        first: None,
        control: None,
        compaction,
    };
    let abort = recovery.request.abort_handle();
    // The UI owns this same token before driver admission. Escape therefore
    // remains effective while session ownership or provider startup waits.
    let _operation = super::queued_compaction::OperationAbort::publish(&aborts, controls, &abort);
    let signal = abort.signal();
    let origin = {
        let read = handle.with_session(|session| {
            let same_branch = recovery
                .request
                .branch_anchor
                .as_deref()
                .is_none_or(|anchor| {
                    session
                        .entries_for_current_path()
                        .iter()
                        .any(|entry| entry.base().id.as_deref() == Some(anchor))
                });
            (session.header.id == recovery.request.owner_session_id && same_branch).then(|| {
                (
                    session.header.id.clone(),
                    session.leaf_id().map(str::to_string),
                )
            })
        });
        let cancelled = signal.wait();
        futures::pin_mut!(read, cancelled);
        match futures::future::select(cancelled, read).await {
            futures::future::Either::Left(_) => Err(Error::Aborted),
            futures::future::Either::Right((result, _)) => result,
        }
    };
    let origin = match origin {
        Ok(Some(origin)) => origin,
        refused => {
            let event = if matches!(refused, Err(Error::Aborted)) {
                PiMsg::AgentError(
                    "Recovered input cancelled; unsent content remains retained.".to_string(),
                )
            } else {
                PiMsg::AgentError(
                    "Recovered input belongs to a different session or branch; nothing was sent."
                        .to_string(),
                )
            };
            let event = if let Some(step) = &recovery.compaction {
                PiMsg::CompactionFinished {
                    request_id: step.request.id.clone(),
                    event: Box::new(event),
                }
            } else {
                event
            };
            let _ = agent_tx.send(event);
            return;
        }
    };
    if let Some(compaction) = recovery.compaction.clone() {
        super::run_compact_command_with_receipt(
            handle,
            compaction.mode,
            compaction.instructions.as_deref(),
            compaction.request,
            agent_tx,
            controls,
            &aborts,
            || recovery.compaction = None,
        )
        .await;
        // The following native batch returns for a separate explicit review.
        // A failed command stays ahead of it in ReplayRecovery.
        return;
    }
    let mut pending = std::mem::take(
        &mut *recovery
            .request
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    if pending.is_empty() {
        return;
    }
    recovery.first = Some(pending.remove(0));
    let first = recovery.first.as_ref().expect("initial recovered input");
    let tx = agent_tx.clone();
    let progress = super::tool_progress::Bridge::new(
        Some(recovery.request.owner_session_id.clone()),
        move |message| {
            let _ = tx.send(message);
        },
    );
    let turn = handle.prompt_controlled_authored_input(
        first.content.clone(),
        first.text.clone(),
        progress.callback(),
    );
    let control = turn.control();
    recovery.control = Some(control.clone());
    if let Err(error) = control.restore_pending(&mut pending) {
        drop(turn);
        *recovery
            .request
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = pending;
        super::report_turn_result(Err(error), agent_tx);
        return;
    }
    {
        let mut slot = controls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.publish(control.clone());
        if slot.current.is_some() {
            slot.current_origin = Some(origin);
        }
    }
    let cancelled = signal.wait();
    futures::pin_mut!(turn, cancelled);
    let result = match futures::future::select(cancelled, turn).await {
        futures::future::Either::Left(((), turn)) => {
            control.abort();
            turn.await
        }
        futures::future::Either::Right((result, _)) => result,
    };
    drop(progress);
    controls
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retire();
    super::report_turn_result(result, agent_tx);
}

#[cfg(test)]
mod tests;
