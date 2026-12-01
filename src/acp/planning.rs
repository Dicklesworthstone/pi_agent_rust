//! Editor plan selection and exact-proposal review through ACP v1.
//!
//! Mode selection is a session operation: reserve before cancelling a running
//! prompt, wait for its durable owner cleanup, then change the native SDK state.
//! Reviewing a proposal never grants permission for its implementation tools.

use super::*;
use crate::model::{AssistantMessage, StopReason, ThinkingLevel};
use crate::plan::{PlanChange, PlanMode, PlanPersistence, PlanState};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Code,
    Plan,
}

impl Mode {
    fn parse(value: Option<&str>) -> std::result::Result<Self, &'static str> {
        match value {
            Some("code") => Ok(Self::Code),
            Some("plan") => Ok(Self::Plan),
            _ => Err("Mode must be 'code' or 'plan'"),
        }
    }

    const fn from_native(mode: PlanMode) -> Self {
        match mode {
            PlanMode::Planning | PlanMode::PendingApproval => Self::Plan,
            PlanMode::Off | PlanMode::Approved => Self::Code,
        }
    }

    const fn id(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Plan => "plan",
        }
    }
}

#[derive(Clone)]
struct ModelOrigin {
    session: crate::extensions::SessionActionOrigin,
    context: Option<crate::plan::PlanContextOrigin>,
}

impl ModelOrigin {
    fn capture(handle: &AgentSessionHandle) -> Self {
        Self {
            session: handle
                .session()
                .session_action_admission_gate()
                .capture_origin(),
            context: handle.session().agent.plan_state().context_origin(),
        }
    }

    fn is_current(&self, handle: &AgentSessionHandle) -> bool {
        handle
            .session()
            .session_action_admission_gate()
            .origin_source()
            .accepts(&self.session)
            && self.context.as_ref().is_some_and(|context| {
                handle
                    .session()
                    .agent
                    .plan_state()
                    .accepts_context_origin(context)
            })
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ModelSelection {
    provider: String,
    model: String,
    thinking: ThinkingLevel,
}

impl ModelSelection {
    fn current(handle: &AgentSessionHandle) -> Self {
        let (provider, model) = handle.model();
        Self {
            provider,
            model,
            thinking: handle.thinking_level().unwrap_or_default(),
        }
    }
}

struct ModelRestore {
    origin: ModelOrigin,
    previous: ModelSelection,
    planner: ModelSelection,
}

impl ModelRestore {
    async fn still_owned(&self, handle: &AgentSessionHandle, cx: &AgentCx) -> Result<bool> {
        if !self.origin.is_current(handle) {
            return Ok(false);
        }
        let current = ModelSelection::current(handle);
        if current == self.planner {
            return Ok(true);
        }
        // A provider fallback still belongs to the planner. Explicit model or
        // effort choices retire this ownership; incidental store contention
        // must not lose the captured execution selection.
        let store = handle.session_store();
        let session = store.lock(cx).await?;
        if !self.origin.is_current(handle) || ModelSelection::current(handle) != current {
            return Ok(false);
        }
        let fallback_thinking = handle.session().clamp_thinking_level_for_model(
            &current.provider,
            &current.model,
            self.planner.thinking,
        );
        Ok(current.thinking == fallback_thinking
            && session
                .active_failover_provenance_for_current_path()
                .is_some_and(|provenance| {
                    provenance.primary_provider == self.planner.provider
                        && provenance.primary_model_id == self.planner.model
                        && provenance
                            .primary_thinking_level
                            .as_deref()
                            .and_then(|level| level.parse::<ThinkingLevel>().ok())
                            == Some(self.planner.thinking)
                        && provenance.fallback_provider == current.provider
                        && provenance.fallback_model_id == current.model
                }))
    }
}

/// Runtime ownership of automatic planner selection. Nothing here reconstructs
/// an execution model from saved history: only a selection made by this owner
/// can later restore the actual provider/model/effort that preceded it.
#[derive(Default)]
pub(super) struct ModelRoles {
    spec: Option<String>,
    restore: Option<ModelRestore>,
    pending: Option<(ModelOrigin, ModelSelection)>,
}

impl ModelRoles {
    pub(super) fn new(cli: &crate::cli::Cli, config: &Config) -> Self {
        Self {
            spec: cli
                .plan
                .clone()
                .or_else(|| {
                    config
                        .model_roles
                        .as_ref()
                        .and_then(|roles| roles.plan.clone())
                })
                .filter(|spec| !spec.trim().is_empty()),
            ..Self::default()
        }
    }

    /// Even an explicit selection of the currently active planner owns the
    /// resulting model. Call only after the explicit SDK transition succeeds.
    pub(super) fn forget(&mut self) {
        self.restore = None;
        self.pending = None;
    }

    pub(super) async fn synchronize(
        &mut self,
        handle: &mut AgentSessionHandle,
        config: &Config,
        cwd: &Path,
        cx: &AgentCx,
        entering: bool,
    ) -> Result<()> {
        let stale = match self.restore.as_ref() {
            Some(restore) => !restore.still_owned(handle, cx).await?,
            None => false,
        };
        if stale
            || self.pending.as_ref().is_some_and(|(origin, expected)| {
                !origin.is_current(handle) || *expected != ModelSelection::current(handle)
            })
        {
            self.forget();
        }
        if Mode::from_native(handle.session().agent.plan_state().mode()) == Mode::Plan {
            if entering && self.spec.is_some() {
                self.pending = Some((
                    ModelOrigin::capture(handle),
                    ModelSelection::current(handle),
                ));
            }
            return self.select_pending(handle, config, cwd, cx).await;
        }
        self.pending = None;
        let Some(restore) = self.restore.as_ref() else {
            return Ok(());
        };
        if !restore.origin.is_current(handle) {
            self.forget();
            return Ok(());
        }
        cx.with_current(handle.set_plan_role_model(
            &restore.previous.provider,
            &restore.previous.model,
            restore.previous.thinking,
            &restore.origin.session,
            restore.origin.context.as_ref(),
        ))
        .await?;
        self.forget();
        Ok(())
    }

    async fn select_pending(
        &mut self,
        handle: &mut AgentSessionHandle,
        config: &Config,
        cwd: &Path,
        cx: &AgentCx,
    ) -> Result<()> {
        let Some((origin, expected)) = self.pending.as_ref() else {
            return Ok(());
        };
        let Some(spec) = self.spec.as_ref() else {
            return Ok(());
        };
        let registry = handle
            .session()
            .model_registry_snapshot()?
            .ok_or_else(|| Error::config("Planning model selection requires a model registry"))?;
        let cli = AcpLaunchOptions {
            plan: Some(spec.clone()),
            ..AcpLaunchOptions::default()
        }
        .selection_cli()?;
        let unresolved = || Error::validation(format!("Unknown configured planning model: {spec}"));
        let resolution =
            crate::app::resolve_role_model(crate::models::ModelRole::Plan, &cli, config, &registry)
                .ok_or_else(unresolved)?;
        // The shared selector's warning carries a placeholder registry entry,
        // not an admitted fallback. Never send a request to that placeholder.
        if resolution.warning.is_some() {
            return Err(unresolved());
        }
        let entry = registry
            .find(
                &resolution.model_entry.model.provider,
                &resolution.model_entry.model.id,
            )
            .ok_or_else(unresolved)?;
        let scope = config
            .model_scope_overrides
            .as_deref()
            .and_then(|overrides| crate::failover::best_scope_override(overrides, cwd));
        if crate::failover::provider_is_disabled(
            config.disabled_providers.as_deref().unwrap_or_default(),
            scope,
            &entry.model.provider,
        ) {
            return Err(Error::validation(format!(
                "Planning provider is disabled: {}",
                entry.model.provider
            )));
        }
        let previous = self
            .restore
            .as_ref()
            .map_or_else(|| expected.clone(), |restore| restore.previous.clone());
        let origin = origin.clone();
        if !origin.is_current(handle) || ModelSelection::current(handle) != *expected {
            self.forget();
            return Ok(());
        }
        let installed = cx
            .with_current(handle.set_plan_role_model(
                &entry.model.provider,
                &entry.model.id,
                resolution.thinking_level.unwrap_or(expected.thinking),
                &origin.session,
                origin.context.as_ref(),
            ))
            .await?;
        self.pending = None;
        if installed {
            let planner = ModelSelection::current(handle);
            self.restore = (planner != previous).then_some(ModelRestore {
                origin,
                previous,
                planner,
            });
        } else {
            self.forget();
        }
        Ok(())
    }
}

pub(super) fn enabled(handle: &AgentSessionHandle) -> bool {
    !handle
        .session()
        .agent
        .shared_tools()
        .snapshot()
        .builtins_disabled()
}

fn choices() -> Value {
    json!([
        {
            "id": "code",
            "name": "Code",
            "description": "Implement changes with permission for each tool."
        },
        {
            "id": "plan",
            "name": "Plan",
            "description": "Explore without mutations and submit a plan for review."
        }
    ])
}

pub(super) fn modes(handle: &AgentSessionHandle) -> Option<Value> {
    enabled(handle).then(|| {
        json!({
            "currentModeId": Mode::from_native(handle.session().agent.plan_state().mode()).id(),
            "availableModes": choices(),
        })
    })
}

pub(super) fn append_option(options: &mut Value, state: &PlanState, available: bool) {
    if !available {
        return;
    }
    let entries = options
        .as_array_mut()
        .expect("ACP config options are an array");
    entries.push(json!({
        "id": "mode",
        "name": "Session Mode",
        "category": "mode",
        "type": "select",
        "currentValue": Mode::from_native(state.mode()).id(),
        "options": [
            {
                "value": "code", "name": "Code",
                "description": "Implement changes with permission for each tool."
            },
            {
                "value": "plan", "name": "Plan",
                "description": "Explore without mutations and submit a plan for review."
            }
        ],
    }));
}

pub(super) fn current_mode(state: &PlanState) -> &'static str {
    Mode::from_native(state.mode()).id()
}

pub(super) fn mode_update(session_id: &str, mode: PlanMode) -> String {
    json_rpc_notification(
        "session/update",
        json!({
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "current_mode_update",
                "currentModeId": Mode::from_native(mode).id(),
            }
        }),
    )
}

impl AcpOutput {
    pub(super) fn session_is_busy(&self, session_id: &str) -> bool {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.prompts.contains_key(session_id) || state.mode_changes.contains(session_id)
    }

    fn reserve_mode_change(&self, session_id: &str) -> Result<ModeChangeGuard> {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopping || state.failure.is_some() {
            return Err(Error::session("ACP session is shutting down"));
        }
        if !state.mode_changes.insert(session_id.to_string()) {
            return Err(Error::session(
                "A session mode change is already in progress",
            ));
        }
        Ok(ModeChangeGuard {
            out: self.clone(),
            session_id: session_id.to_string(),
            started: false,
            settled: false,
        })
    }

    fn mode_change_admitted(&self) -> bool {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !state.stopping && state.failure.is_none()
    }
}

struct ModeChangeGuard {
    out: AcpOutput,
    session_id: String,
    started: bool,
    settled: bool,
}

impl Drop for ModeChangeGuard {
    fn drop(&mut self) {
        let mut state = self
            .out
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.mode_changes.remove(&self.session_id);
        if self.started && !self.settled {
            self.out.shared.record_failure(
                &mut state,
                "ACP mode change ended before session cleanup completed",
            );
        }
    }
}

/// Keep the dispatcher available for cancelled permission, file and terminal
/// replies while the previous turn returns its session owner.
#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch(
    params: &Value,
    id: Value,
    config_surface: bool,
    initialized: bool,
    sessions: &AcpSessionsMap,
    cx: &AgentCx,
    out: &AcpOutput,
    runtime: &RuntimeHandle,
) {
    if !initialized {
        let _ = out.send(json_rpc_error(
            id,
            INVALID_REQUEST,
            "Server not initialized",
        ));
        return;
    }
    let Some(session_id) = params
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
    else {
        let _ = out.send(json_rpc_error(
            id,
            INVALID_PARAMS,
            "Missing required parameter: sessionId",
        ));
        return;
    };
    let value = params
        .get(if config_surface { "value" } else { "modeId" })
        .and_then(Value::as_str);
    let mode = match Mode::parse(value) {
        Ok(mode) => mode,
        Err(message) => {
            let _ = out.send(json_rpc_error(id, INVALID_PARAMS, message));
            return;
        }
    };
    let state = if let Ok(sessions) = sessions.lock(cx).await {
        sessions.get(session_id).cloned()
    } else {
        let _ = out.send(json_rpc_error(
            id,
            INTERNAL_ERROR,
            "Session registry is unavailable",
        ));
        return;
    };
    let Some(state) = state else {
        let _ = out.send(json_rpc_error(id, SESSION_NOT_FOUND, "Session not found"));
        return;
    };
    let mut reservation = match out.reserve_mode_change(session_id) {
        Ok(reservation) => reservation,
        Err(error) => {
            let _ = out.send(json_rpc_error(id, PROMPT_IN_PROGRESS, error.to_string()));
            return;
        }
    };
    // Reservation precedes cancellation: another prompt cannot acquire the
    // session in the interval between the old turn and the new mode.
    out.abort_prompt(session_id);
    let session_id = session_id.to_string();
    let output = out.clone();
    let owner = cx.clone();
    let response_id = id.clone();
    let spawned = runtime.try_spawn(async move {
        reservation.started = true;
        let wait = async {
            while output.prompt_is_active(&session_id) {
                sleep(wall_now(), Duration::from_millis(5)).await;
            }
        };
        let result = match timeout(wall_now(), Duration::from_secs(30), Box::pin(wait)).await {
            Ok(()) => apply_selection(state, mode, &session_id, &owner, &output).await,
            Err(_) => Err(JsonRpcError {
                code: PROMPT_IN_PROGRESS,
                message: "The previous prompt has not completed its cleanup; mode was not changed"
                    .into(),
                data: None,
            }),
        };
        let response = match result {
            Ok(configuration) => json_rpc_ok(
                response_id,
                if config_surface {
                    json!({"configOptions": configuration})
                } else {
                    json!({})
                },
            ),
            Err(error) => serde_json::to_string(&JsonRpcResponse {
                jsonrpc: "2.0".into(),
                id: response_id,
                result: None,
                error: Some(error),
            })
            .expect("serialize mode response"),
        };
        reservation.settled = true;
        drop(reservation);
        let _ = output.send(response);
    });
    if spawned.is_err() {
        let _ = out.send(json_rpc_error(
            id,
            INTERNAL_ERROR,
            "Cannot start ACP mode change",
        ));
    }
}

async fn apply_selection(
    state: Arc<Mutex<AcpSessionState>>,
    mode: Mode,
    session_id: &str,
    cx: &AgentCx,
    out: &AcpOutput,
) -> std::result::Result<Value, JsonRpcError> {
    let failure = |code, message: &str| JsonRpcError {
        code,
        message: message.into(),
        data: None,
    };
    if !out.mode_change_admitted() || cx.is_cancel_requested() {
        return Err(failure(
            INVALID_REQUEST,
            "Session mode change was cancelled",
        ));
    }
    if out.shared.files.has_write(session_id) || out.shared.terminals.has_unsettled(session_id) {
        return Err(failure(
            PROMPT_IN_PROGRESS,
            "Waiting for editor file writes or terminal cleanup before changing mode",
        ));
    }
    let mut state = OwnedMutexGuard::lock(state, cx)
        .await
        .map_err(|_| failure(INTERNAL_ERROR, "Session state is unavailable"))?;
    let available_models = state.available_models.clone();
    let config = Arc::clone(&state.config);
    let cwd = state.cwd.clone();
    let AcpSessionState {
        agent_session,
        plan_models,
        ..
    } = &mut *state;
    let handle = agent_session.as_mut().ok_or_else(|| {
        failure(
            PROMPT_IN_PROGRESS,
            "Session owner has not finished its prompt",
        )
    })?;
    if !enabled(handle) {
        return Err(failure(
            INVALID_PARAMS,
            "Session modes are unavailable while built-in tools are disabled",
        ));
    }
    handle
        .session()
        .ensure_provider_reentry_allowed()
        .map_err(|_| {
            failure(
                INTERNAL_ERROR,
                "Session persistence is unconfirmed; resume the saved session before changing mode",
            )
        })?;
    let current = handle.session().agent.plan_state().mode();
    let change = if Mode::from_native(current) == mode {
        PlanChange {
            mode: current,
            changed: false,
            persistence: PlanPersistence::Unchanged,
        }
    } else {
        match mode {
            Mode::Plan => handle.enter_plan_mode(cx).await,
            Mode::Code => handle.exit_plan_mode(cx).await,
        }
        .map_err(|error| failure(INVALID_PARAMS, &error.to_string()))?
    };
    // Native transitions are live before saving. Never report a failed save as
    // a rollback or allow a provider to act on an undurable approval.
    let persistence = confirm_persistence(handle, &change.persistence);
    let model_selection = if persistence.is_ok() {
        plan_models
            .synchronize(
                handle,
                &config,
                &cwd,
                cx,
                mode == Mode::Plan && Mode::from_native(current) != Mode::Plan,
            )
            .await
    } else {
        Ok(())
    };
    out.send(mode_update(session_id, change.mode))
        .map_err(|_| failure(INTERNAL_ERROR, "ACP output is unavailable"))?;
    let configuration = config_options_for_handle(handle, &available_models, &config, &cwd)
        .map_err(|_| {
            failure(
                INTERNAL_ERROR,
                "Session mode changed but configuration is unavailable",
            )
        })?;
    out.send(config_options_update(session_id, &configuration))
        .map_err(|_| failure(INTERNAL_ERROR, "ACP output is unavailable"))?;
    if persistence.is_err() {
        return Err(JsonRpcError {
            code: INTERNAL_ERROR,
            message: "Session mode changed in memory, but saving failed. Further prompts are blocked; resume the saved session.".into(),
            data: Some(json!({
                "applied": change.changed,
                "currentModeId": Mode::from_native(change.mode).id(),
                "planPersistence": "unconfirmed",
            })),
        });
    }
    if let Err(error) = model_selection {
        return Err(JsonRpcError {
            code: if error.is_session_persistence() {
                INTERNAL_ERROR
            } else {
                INVALID_PARAMS
            },
            message: format!(
                "Session is in {} mode, but its model transition failed: {error}",
                Mode::from_native(change.mode).id(),
            ),
            data: Some(json!({
                "applied": change.changed,
                "currentModeId": Mode::from_native(change.mode).id(),
                "modelSelection": "failed",
            })),
        });
    }
    Ok(configuration)
}

fn confirm_persistence(handle: &AgentSessionHandle, persistence: &PlanPersistence) -> Result<()> {
    if let PlanPersistence::Unconfirmed { reason } = persistence {
        handle
            .session()
            .provider_admission_gate()
            .block(format!("ACP plan persistence is unconfirmed: {reason}"));
        return Err(Error::session_persistence(
            "ACP plan transition was not saved",
        ));
    }
    Ok(())
}

/// Extension models are available only after startup. The readonly gate is
/// already installed; select its configured planner before publishing the
/// session. A restored session has no inherited execution-model authority.
pub(super) async fn initialize_models(state: &mut AcpSessionState, cx: &AgentCx) -> Result<()> {
    let handle = state
        .agent_session
        .as_mut()
        .ok_or_else(|| Error::session("Cannot select planning models without the session owner"))?;
    let planning = Mode::from_native(handle.session().agent.plan_state().mode()) == Mode::Plan;
    state
        .plan_models
        .synchronize(handle, &state.config, &state.cwd, cx, planning)
        .await
}

/// Apply launch intent once, before admitting a newly constructed session.
/// A saved pending proposal keeps its exact review identity; merely loading
/// it never grants execution approval, even when auto-approval is configured.
pub(super) async fn initialize_launch(
    state: &mut AcpSessionState,
    options: &AcpOptions,
    cx: &AgentCx,
) -> Result<()> {
    if !options.launch.plan_mode {
        return Ok(());
    }
    if cx.is_cancel_requested() {
        return Err(Error::Aborted);
    }
    let handle = state
        .agent_session
        .as_mut()
        .ok_or_else(|| Error::session("Cannot initialize planning without the session owner"))?;
    if !enabled(handle) {
        return Err(Error::validation(
            "Cannot start in plan mode while built-in tools are disabled",
        ));
    }
    handle.session().ensure_provider_reentry_allowed()?;
    if Mode::from_native(handle.session().agent.plan_state().mode()) == Mode::Plan {
        return Ok(());
    }
    let change = handle.enter_plan_mode(cx).await?;
    confirm_persistence(handle, &change.persistence)
}

/// Restoring never imports an execution approval. SDK checkpoint recovery
/// demotes approved plans to a fresh, session-owned pending review.
pub(super) async fn restore(state: &mut AcpSessionState, cx: &AgentCx) -> Result<()> {
    let Some(handle) = state.agent_session.as_mut() else {
        return Err(Error::session(
            "Cannot restore planning without the session owner",
        ));
    };
    let replayed = {
        let store = handle.session_store();
        let session = store.lock(cx).await?;
        crate::plan::replayed_plan_mode(&session)
    };
    if !enabled(handle) {
        if replayed != PlanMode::Off {
            return Err(Error::validation(
                "Cannot restore a planning session while built-in tools are disabled",
            ));
        }
        return Ok(());
    }
    let change = match handle.restore_plan_checkpoint(cx).await {
        Ok(change) => change,
        Err(Error::Validation(message)) if message.starts_with("[PLAN_CHECKPOINT_MISSING]") => {
            if replayed == PlanMode::Off {
                return Ok(());
            }
            // Old sessions may contain mode journals without recoverable plan
            // text. Preserve the read-only gate and require a fresh proposal.
            handle.enter_plan_mode(cx).await?
        }
        Err(error) => return Err(error),
    };
    confirm_persistence(handle, &change.persistence)
}

/// Native PlanState owns authorization; this transient block tells the model
/// what the editor selected. Remove it before approving so the SDK's owned plan
/// pin does not retain obsolete read-only instructions during implementation.
pub(super) struct PromptGuidance {
    block: String,
    prior_was_none: bool,
}

impl PromptGuidance {
    pub(super) fn install(handle: &mut AgentSessionHandle) -> Option<Self> {
        let mode = handle.session().agent.plan_state().mode();
        let instruction = match mode {
            PlanMode::Planning => {
                "Investigate with read, search and analysis tools only. Do not create, edit or delete files or run processes. Prepare a concrete plan with the goal, ordered steps, files to change and verification. Call submit_plan with the complete proposal, then finish your turn and await the editor's review. Implementation requires the user's approval of that exact proposal."
            }
            PlanMode::PendingApproval => {
                "A submitted proposal is awaiting the editor's review. Keep all work read-only. Do not submit a replacement or implement the proposal. Finish your turn so the editor can review the existing plan."
            }
            PlanMode::Off | PlanMode::Approved => return None,
        };
        let marker = uuid::Uuid::new_v4();
        let block = format!(
            "\n\n<!-- pi-acp-plan-mode:{marker} -->\nACP session mode: Plan.\n{instruction}\n<!-- /pi-acp-plan-mode:{marker} -->"
        );
        let prior = handle.session().agent.system_prompt();
        let prior_was_none = prior.is_none();
        let prompt = format!("{}{}", prior.unwrap_or_default(), block);
        handle.session_mut().agent.set_system_prompt(Some(prompt));
        Some(Self {
            block,
            prior_was_none,
        })
    }

    pub(super) fn remove(self, handle: &mut AgentSessionHandle) {
        let current = handle.session().agent.system_prompt();
        let Some(current) = current else { return };
        if !current.contains(&self.block) {
            return;
        }
        // Match only the uniquely owned block, preserving unrelated prompt
        // additions made by native extensions while the turn was running.
        let prompt = current.replace(&self.block, "");
        handle
            .session_mut()
            .agent
            .set_system_prompt(if prompt.is_empty() && self.prior_was_none {
                None
            } else {
                Some(prompt)
            });
    }
}

fn review_request(request_id: &Value, session_id: &str, text: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/request_permission",
        "params": {
            "sessionId": session_id,
            "toolCall": {
                "toolCallId": request_id,
                "title": "Review plan before implementation",
                "kind": "switch_mode",
                "status": "pending",
                "content": [{"type": "content", "content": {"type": "text", "text": text}}],
            },
            "options": [
                {"optionId": ACP_PERMISSION_ALLOW_ONCE, "name": "Approve plan and implement", "kind": "allow_once"},
                {"optionId": ACP_PERMISSION_REJECT_ONCE, "name": "Reject plan and keep planning", "kind": "reject_once"}
            ],
        }
    }).to_string()
}

/// Bridge one native submission into the editor's permission dialog. The exact
/// review stays owned across the await; an old answer cannot approve new text.
#[allow(clippy::too_many_arguments)]
pub(super) async fn finish_turn(
    handle: &mut AgentSessionHandle,
    initial: Result<AssistantMessage>,
    abort: AbortSignal,
    cx: &AgentCx,
    out: &AcpOutput,
    session_id: &str,
    updates: &AcpRecoveryUpdates,
    auto_approve: bool,
    models: &mut ModelRoles,
    on_event: Arc<dyn Fn(AgentEvent) + Send + Sync>,
) -> Result<AssistantMessage> {
    let message = initial?;
    if !matches!(
        message.stop_reason,
        StopReason::Stop | StopReason::ToolUse | StopReason::PauseTurn
    ) {
        return Ok(message);
    }
    finish_command(
        handle,
        abort,
        cx,
        out,
        session_id,
        updates,
        auto_approve,
        models,
        on_event,
    )
    .await
    .unwrap_or(Ok(message))
}

/// Extension commands can submit plans through their generated native turns.
/// Run the same owned review after the command's persistence boundary.
#[allow(clippy::too_many_arguments)]
pub(super) async fn finish_command(
    handle: &mut AgentSessionHandle,
    abort: AbortSignal,
    cx: &AgentCx,
    out: &AcpOutput,
    session_id: &str,
    updates: &AcpRecoveryUpdates,
    auto_approve: bool,
    models: &mut ModelRoles,
    on_event: Arc<dyn Fn(AgentEvent) + Send + Sync>,
) -> Option<Result<AssistantMessage>> {
    match review_pending(
        handle,
        &abort,
        cx,
        out,
        session_id,
        updates,
        auto_approve,
        models,
    )
    .await
    {
        Ok(true) => Some(
            handle
                .continue_turn_with_abort(abort, move |event| on_event(event))
                .await,
        ),
        Ok(false) => None,
        Err(error) => Some(Err(error)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn review_pending(
    handle: &mut AgentSessionHandle,
    abort: &AbortSignal,
    cx: &AgentCx,
    out: &AcpOutput,
    session_id: &str,
    updates: &AcpRecoveryUpdates,
    auto_approve: bool,
    models: &mut ModelRoles,
) -> Result<bool> {
    if abort.is_aborted() || cx.is_cancel_requested() {
        return Err(Error::Aborted);
    }
    handle.session().ensure_provider_reentry_allowed()?;
    // Publish mode changes caused by native prompt/extension actions before
    // presenting review, including legacy clients that do not use configOptions.
    updates.finish(handle);
    let Some(review) = handle.pending_plan_review()? else {
        return Ok(false);
    };
    let decision = if auto_approve {
        Some(true)
    } else {
        request_review_decision(abort, cx, out, session_id, review.text()).await?
    };
    if abort.is_aborted() || cx.is_cancel_requested() {
        return Err(Error::Aborted);
    }
    if !out.mode_change_admitted()
        || out
            .prompt_input(session_id)
            .is_some_and(|input| !input.permits_tool())
    {
        return Ok(false);
    }
    let Some(approved) = decision else {
        return Ok(false);
    };
    // Auto-approval skips only the separate review dialog. Both paths approve
    // the same exact native proposal, persist it and install its execution pin;
    // implementation tools still request their own editor permissions.
    let change = if approved {
        handle.approve_plan_review(cx, &review).await?
    } else {
        handle.reject_plan_review(cx, &review).await?
    };
    let persistence = confirm_persistence(handle, &change.persistence);
    updates.finish(handle);
    persistence?;
    if approved {
        let restored = mcp::cancellable(
            abort,
            cx,
            models.synchronize(handle, &updates.config, &updates.cwd, cx, false),
        )
        .await
        .unwrap_or(Err(Error::Aborted));
        updates.finish(handle);
        restored?;
    }
    // The caller continues the approved conversation without fabricating a
    // user message. Retry, cancellation, budgets and saving remain SDK-owned.
    Ok(approved)
}

async fn request_review_decision(
    abort: &AbortSignal,
    cx: &AgentCx,
    out: &AcpOutput,
    session_id: &str,
    text: &str,
) -> Result<Option<bool>> {
    let request_id = json!(format!("pi-plan-permission-{}", uuid::Uuid::new_v4()));
    let key = json_rpc_id_key(&request_id);
    let (sender, mut receiver) = oneshot::channel();
    if out
        .register_permission(
            key.clone(),
            session_id,
            request_id.clone(),
            sender,
            review_request(&request_id, session_id, text),
        )
        .is_err()
    {
        return if abort.is_aborted() {
            Err(Error::Aborted)
        } else {
            Ok(None)
        };
    }
    let pending = PendingPermissionGuard {
        pending: Arc::clone(&out.shared.pending_permissions),
        key,
    };
    let response = timeout(
        wall_now(),
        acp_permission_timeout(),
        Box::pin(receiver.recv(cx.cx())),
    )
    .await;
    drop(pending);
    if abort.is_aborted() || cx.is_cancel_requested() {
        return Err(Error::Aborted);
    }
    let Ok(Ok(response)) = response else {
        let _ = out.send(json_rpc_notification(
            "$/cancel_request",
            json!({"requestId": request_id}),
        ));
        return Ok(None);
    };
    let approved = matches!(
        permission_response_to_decision(&response),
        ToolApprovalDecision::Allow
    );
    let rejected = response.get("error").is_none()
        && response["outcome"]["outcome"] == "selected"
        && response["outcome"]["optionId"] == ACP_PERMISSION_REJECT_ONCE;
    if !approved && !rejected {
        return Ok(None);
    }
    Ok(Some(approved))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_reservation_covers_the_interval_after_an_old_prompt_retires() {
        let (sender, _receiver) = std::sync::mpsc::sync_channel(8);
        let output = AcpOutput::new(sender);
        let (abort, _) = AbortHandle::new();
        let prompt = output.begin_prompt("session".into(), abort).unwrap();
        let mode = output.reserve_mode_change("session").unwrap();
        assert!(output.reserve_mode_change("session").is_err());
        drop(prompt);
        assert!(!output.prompt_is_active("session"));
        assert!(output.session_is_busy("session"));
        let (abort, _) = AbortHandle::new();
        assert!(output.begin_prompt("session".into(), abort).is_err());
        drop(mode);
        assert!(!output.session_is_busy("session"));
        let (abort, _) = AbortHandle::new();
        let _next = output.begin_prompt("session".into(), abort).unwrap();
    }
}
