//! ACP session recovery, independent forks and transcript replay.
//! Loading or forking never runs an agent turn.
//!
//! Session IDs are catalog keys, not paths. Disk recovery is restricted to the
//! explicitly configured session directory and the requested workspace. Replay
//! walks the selected branch, not the compacted provider context or sibling
//! branches, and does not grant authority to historic tool calls.

use super::{
    AcpOptions, AcpOutput, AcpPermissionClient, AcpSessionsMap, AgentCx, INTERNAL_ERROR,
    INVALID_PARAMS, PROMPT_IN_PROGRESS, SESSION_NOT_FOUND, build_acp_session, classify_tool_kind,
    content, json_rpc_notification, session_setup_response,
};
use crate::model::{ContentBlock, Message, UserContent};
use crate::session::{Session, SessionEntry, session_message_to_model};
use crate::session_index::{SessionIndex, SessionMeta};
use asupersync::channel::oneshot;
use asupersync::sync::{Mutex, OwnedMutexGuard};
use asupersync::time::{sleep, timeout, wall_now};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::TrySendError;
use std::time::Duration;

#[derive(Debug)]
pub(super) struct HistoryError {
    pub(super) code: i64,
    pub(super) message: String,
}

type HistoryResult<T> = std::result::Result<T, HistoryError>;

impl HistoryError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: INVALID_PARAMS,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: INTERNAL_ERROR,
            message: message.into(),
        }
    }

    fn missing() -> Self {
        Self {
            code: SESSION_NOT_FOUND,
            message:
                "Session not found in the requested workspace and configured session directory"
                    .into(),
        }
    }

    fn busy() -> Self {
        Self {
            code: PROMPT_IN_PROGRESS,
            message: "Cannot load or resume a session while a prompt is in progress".into(),
        }
    }
}

pub(super) fn requested_session_id(params: &Value) -> HistoryResult<&str> {
    let id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty() && id.len() <= 1024)
        .ok_or_else(|| HistoryError::invalid("Missing or invalid sessionId"))?;
    // Do not interpret even a path-looking ID as a filename. The catalog
    // lookup below uses exact equality, not a prefix or substring match.
    Ok(id)
}

pub(super) fn requested_cwd(params: &Value) -> HistoryResult<PathBuf> {
    let raw = params
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or_else(|| HistoryError::invalid("Missing required parameter: cwd"))?;
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(HistoryError::invalid(
            "cwd must be an absolute directory path",
        ));
    }
    let canonical = path
        .canonicalize()
        .map_err(|_| HistoryError::invalid("cwd must name an accessible directory"))?;
    if !canonical.is_dir() {
        return Err(HistoryError::invalid("cwd must name a directory"));
    }
    Ok(canonical)
}

fn same_workspace(stored: &Path, requested: &Path) -> bool {
    stored.canonicalize().is_ok_and(|path| path == requested)
}

/// Refresh the derived catalog on a worker, not the ACP runtime thread. Scan
/// the configured root rather than just encode_cwd(canonical_cwd): sessions
/// saved through a workspace symlink can live under a differently named folder.
/// Unlike the terminal picker, keep distinct stores with the same ID visible
/// here so recovery never silently chooses between divergent transcripts.
async fn saved_catalog(root: &Path) -> HistoryResult<Vec<SessionMeta>> {
    let root = root.to_path_buf();
    let (tx, mut rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("acp-session-catalog".into())
        .spawn(move || {
            let index = SessionIndex::for_sessions_root(&root);
            let result = index.reindex_all().and_then(|()| index.list_sessions(None));
            let cx = AgentCx::for_request();
            let _ = tx.send(cx.cx(), result);
        })
        .map_err(|error| {
            HistoryError::internal(format!("Cannot start session discovery: {error}"))
        })?;
    let cx = AgentCx::for_current_or_request();
    rx.recv(cx.cx())
        .await
        .map_err(|_| HistoryError::internal("Session discovery was interrupted"))?
        .map_err(|error| HistoryError::internal(format!("Cannot discover saved sessions: {error}")))
}

/// Reopen the original backing store, never a new session or a copied transcript.
async fn open_saved_session(id: &str, cwd: &Path, root: Option<&Path>) -> HistoryResult<Session> {
    let root = root.ok_or_else(HistoryError::missing)?;
    let root = root.canonicalize().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            HistoryError::missing()
        } else {
            HistoryError::internal(format!(
                "Cannot access configured session directory: {error}"
            ))
        }
    })?;
    let candidates = saved_catalog(&root).await?;
    let mut matching_paths = HashSet::new();
    for candidate in candidates
        .iter()
        .filter(|entry| entry.id == id && same_workspace(Path::new(&entry.cwd), cwd))
    {
        let path = Path::new(&candidate.path).canonicalize().map_err(|error| {
            HistoryError::internal(format!("Cannot resolve saved session: {error}"))
        })?;
        if !path.starts_with(&root) || !path.is_file() {
            return Err(HistoryError::invalid(
                "Saved session is outside the configured session directory",
            ));
        }
        matching_paths.insert(path);
    }
    if matching_paths.len() > 1 {
        return Err(HistoryError::invalid(
            "Ambiguous sessionId: multiple saved stores have this ID",
        ));
    }
    let path = matching_paths
        .into_iter()
        .next()
        .ok_or_else(HistoryError::missing)?;
    // The catalog groups by the current attachment, while header.cwd keeps
    // original provenance. The native resolver checks off-branch/lazy-store
    // bindings and rejects a source changed between discovery and open.
    let session = crate::session_workdir::open_session_for_runtime(&path, cwd)
        .await
        .map_err(|error| HistoryError::internal(format!("Cannot reopen saved session: {error}")))?;
    // Metadata can be stale. The decoded store, not its cached catalog row,
    // owns the identity and workspace that will be installed in the live map.
    if session.header.id != id {
        return Err(HistoryError::invalid(
            "Saved session identity or workspace does not match the request",
        ));
    }
    Ok(session)
}

/// Resolve live or saved state and return the same configuration surface as a
/// new session. The dispatcher serializes management requests and rejects an
/// active prompt before entering this function, including a not-yet-polled one.
/// A load replays before its caller sends the response; resume deliberately does
/// not replay, so clients that retained their transcript do not duplicate it.
pub(super) async fn load(
    params: &Value,
    options: &AcpOptions,
    permission_client: &AcpPermissionClient,
    sessions: &AcpSessionsMap,
    cx: &AgentCx,
    out: &AcpOutput,
    replay: bool,
) -> HistoryResult<Value> {
    let id = requested_session_id(params)?;
    let cwd = requested_cwd(params)?;
    let supplied = super::mcp::parse_servers(params, &cwd, options.launch.no_mcp)
        .map_err(HistoryError::invalid)?;
    let live = {
        let guard = sessions
            .lock(cx)
            .await
            .map_err(|_| HistoryError::internal("Session registry is unavailable"))?;
        guard.get(id).cloned()
    };
    let state = if let Some(state) = live {
        {
            let guard = OwnedMutexGuard::lock(Arc::clone(&state), cx)
                .await
                .map_err(|_| HistoryError::internal("Session state is unavailable"))?;
            if !same_workspace(&guard.cwd, &cwd) {
                return Err(HistoryError::invalid(
                    "Session belongs to a different workspace",
                ));
            }
            if guard.agent_session.is_none() {
                return Err(HistoryError::busy());
            }
            super::mcp::check_reattach(guard.mcp.as_ref(), supplied.as_deref(), &cwd)
                .map_err(HistoryError::invalid)?;
        }
        state
    } else {
        let saved = open_saved_session(id, &cwd, options.session_dir.as_deref()).await?;
        let (loaded_id, mut state) =
            build_acp_session(saved, true, cwd.clone(), options, Some(permission_client)).map_err(
                |error| HistoryError::internal(format!("Cannot restore agent session: {error}")),
            )?;
        if loaded_id != id {
            return Err(HistoryError::internal("Restored session identity changed"));
        }
        let mcp_state = super::mcp::prepare(&cwd, &state.global_dir, supplied.unwrap_or_default());
        if let (Some(agent), Some(mcp_state)) = (state.agent_session.as_mut(), mcp_state.as_ref()) {
            super::mcp::mount(agent.session_mut(), mcp_state);
        }
        state.mcp = mcp_state;
        super::planning::restore(&mut state, cx)
            .await
            .map_err(|error| {
                HistoryError::internal(format!("Cannot restore session planning state: {error}"))
            })?;
        super::planning::initialize_launch(&mut state, options, cx)
            .await
            .map_err(|error| {
                HistoryError::invalid(format!("Cannot initialize session planning: {error}"))
            })?;
        super::boot_acp_extensions(&mut state, options)
            .await
            .map_err(|error| {
                HistoryError::internal(format!("Cannot load ACP extensions: {error}"))
            })?;
        super::planning::initialize_models(&mut state, cx)
            .await
            .map_err(|error| {
                HistoryError::invalid(format!("Cannot select session planning model: {error}"))
            })?;
        super::arm_acp_prewalk(&mut state, options)
            .await
            .map_err(|error| HistoryError::invalid(format!("Cannot arm prewalk: {error}")))?;
        let state = Arc::new(Mutex::new(state));
        let mut guard = sessions
            .lock(cx)
            .await
            .map_err(|_| HistoryError::internal("Session registry is unavailable"))?;
        guard.insert(id.to_string(), Arc::clone(&state));
        state
    };

    let guard = OwnedMutexGuard::lock(state, cx)
        .await
        .map_err(|_| HistoryError::internal("Session state is unavailable"))?;
    if !same_workspace(&guard.cwd, &cwd) {
        return Err(HistoryError::invalid(
            "Session belongs to a different workspace",
        ));
    }
    let agent = guard
        .agent_session
        .as_ref()
        .ok_or_else(HistoryError::busy)?;
    let response = session_setup_response(id, &guard)
        .map_err(|error| HistoryError::internal(error.to_string()))?
        .ok_or_else(HistoryError::busy)?;
    {
        let session = OwnedMutexGuard::lock(agent.session_store(), cx)
            .await
            .map_err(|_| HistoryError::internal("Session history is unavailable"))?;
        if replay {
            replay_session(&session, id, out).await?;
        }
        // The current task plan is session state, so resume restores it even
        // when the client retains its conversation and requests no replay.
        if let Some(update) = current_plan_update(&session) {
            send_update(out, id, update).await?;
        }
    }
    if let Some(notification) = super::commands::for_state(id, &guard) {
        // This is configuration, not replayed conversation content; resume
        // remains history-free. Servers connect only through native trust.
        send_line(out, notification).await?;
    }
    Ok(response)
}

/// Create a new active session without moving or shutting down the source.
/// The dispatcher serializes management requests, and prompt reservations also
/// protect work that has not yet taken its agent out of the source state.
pub(super) async fn fork(
    params: &Value,
    options: &AcpOptions,
    permission_client: &AcpPermissionClient,
    sessions: &AcpSessionsMap,
    cx: &AgentCx,
    out: &AcpOutput,
) -> HistoryResult<Value> {
    let id = requested_session_id(params)?;
    let cwd = requested_cwd(params)?;
    match params.get("additionalDirectories") {
        None | Some(Value::Null) => {}
        Some(Value::Array(roots)) if roots.is_empty() => {}
        _ => {
            return Err(HistoryError::invalid(
                "ACP forks support only cwd; additionalDirectories must be empty",
            ));
        }
    }
    let servers = super::mcp::parse_servers(params, &cwd, options.launch.no_mcp)
        .map_err(HistoryError::invalid)?
        .unwrap_or_default();
    if out.session_is_busy(id)
        || out.shared.files.has_write(id)
        || out.shared.terminals.has_unsettled(id)
    {
        return Err(HistoryError {
            code: PROMPT_IN_PROGRESS,
            message:
                "Cannot fork while a prompt, editor file write, or terminal cleanup is in progress"
                    .into(),
        });
    }
    let live = {
        let guard = sessions
            .lock(cx)
            .await
            .map_err(|_| HistoryError::internal("Session registry is unavailable"))?;
        guard.get(id).cloned()
    };
    let live = match live {
        Some(state) => Some(
            OwnedMutexGuard::lock(state, cx)
                .await
                .map_err(|_| HistoryError::internal("Session state is unavailable"))?,
        ),
        None => None,
    };
    let handle = if let Some(state) = live.as_ref() {
        if !same_workspace(&state.cwd, &cwd) {
            return Err(HistoryError::invalid(
                "Session belongs to a different workspace",
            ));
        }
        let handle = state
            .agent_session
            .as_ref()
            .ok_or_else(HistoryError::busy)?;
        handle
            .session()
            .ensure_provider_reentry_allowed()
            .map_err(|error| {
                HistoryError::internal(format!("Cannot fork an unavailable session: {error}"))
            })?;
        Some(handle)
    } else {
        None
    };
    let options = options.for_workspace(&cwd).map_err(|error| {
        HistoryError::invalid(format!("Cannot load fork workspace settings: {error}"))
    })?;
    // Use the same action-before-store order as native session mutations.
    // The source remains admitted after this snapshot guard is released.
    let actions = handle.map(|handle| handle.session().session_action_admission_gate());
    let action_permit = match actions.as_ref() {
        Some(actions) => Some(actions.acquire(cx.cx()).await.map_err(|error| {
            HistoryError::internal(format!("Cannot reserve source session: {error}"))
        })?),
        None => None,
    };
    let source_store = if let Some(handle) = handle {
        handle.session_store()
    } else {
        Arc::new(Mutex::new(
            open_saved_session(id, &cwd, options.session_dir.as_deref()).await?,
        ))
    };
    let mut source = OwnedMutexGuard::lock(source_store, cx)
        .await
        .map_err(|_| HistoryError::internal("Session history is unavailable"))?;
    let save_source = handle.is_some_and(|handle| handle.session().save_enabled());
    let mut budget = if let Some(handle) = handle {
        handle.session().agent.cost_budget().cloned()
    } else {
        crate::cost::resolve_budget(
            &source,
            options.config.session.as_ref(),
            options.launch.warn_cost,
            options.launch.max_cost,
            None,
        )
        .map_err(|error| HistoryError::internal(format!("Cannot restore model spend: {error}")))?
    };
    if save_source {
        if let Some(budget) = &budget {
            // ACP construction is lazy: a live session can be forked before
            // its first prompt. Register its durable writer before a child
            // can bill the shared account or publish that source reference.
            let source_admission = handle
                .map(|handle| handle.session().provider_admission_gate())
                .unwrap_or_default();
            if let Err(error) = crate::agent::flush_turn_autosave(
                &mut source,
                &source_admission,
                crate::session::AutosaveFlushTrigger::Manual,
                Some((budget, cx.cx())),
            )
            .await
            {
                source_admission.block(error.to_string());
                return Err(HistoryError::internal(format!(
                    "Cannot save source model spend: {error}"
                )));
            }
        } else {
            source.save().await.map_err(|error| {
                HistoryError::internal(format!("Cannot save source session: {error}"))
            })?;
        }
        if let Some(active) = &budget {
            let prepared = active.prepare_handoff(&source).map_err(|error| {
                HistoryError::internal(format!("Cannot prepare fork model spend: {error}"))
            })?;
            prepared.checkpoint(&mut source).map_err(|error| {
                HistoryError::internal(format!("Cannot checkpoint fork ancestry: {error}"))
            })?;
            source.save().await.map_err(|error| {
                HistoryError::internal(format!("Cannot save fork ancestry: {error}"))
            })?;
            budget = Some(prepared);
        }
    }
    let model = handle
        .map(crate::sdk::AgentSessionHandle::model)
        .or_else(|| source.effective_model_for_current_path());
    let thinking = handle
        .and_then(crate::sdk::AgentSessionHandle::thinking_level)
        .map(|level| level.to_string())
        .or_else(|| source.effective_thinking_level_for_current_path());
    let plan = source.plan_fork_current_context().map_err(|error| {
        HistoryError::internal(format!("Cannot snapshot source conversation: {error}"))
    })?;
    let (mut candidate, save_enabled) =
        super::new_acp_session(options.session_dir.as_ref(), &options.config, &cwd);
    candidate.init_from_fork_plan(plan);
    crate::plan::inherit_fork_checkpoint(&mut candidate, &source.header.id).map_err(|error| {
        HistoryError::invalid(format!("Cannot inherit fork planning state: {error}"))
    })?;
    // A new session receives exactly the request's workspace authority. ACP
    // does not currently offer additional roots, even if a terminal source did.
    candidate.set_additional_roots(&[]);
    // Keep original-cwd provenance consistent with copied binding records.
    // Explicitly bind the new runtime so an off-branch source attachment
    // cannot redirect a future CLI/SDK resume to a different directory.
    crate::session_workdir::attach_session_workdir(&mut candidate, &cwd)
        .map_err(|error| HistoryError::invalid(format!("Cannot bind fork workspace: {error}")))?;
    if let Some((provider, model)) = model {
        if candidate.effective_model_for_current_path() != Some((provider.clone(), model.clone())) {
            candidate.append_model_change(provider.clone(), model.clone());
        }
        candidate.set_model_header(Some(provider), Some(model), None);
    }
    if let Some(thinking) = thinking {
        if candidate
            .effective_thinking_level_for_current_path()
            .as_ref()
            != Some(&thinking)
        {
            candidate.append_thinking_level_change(thinking.clone());
        }
        candidate.set_model_header(None, None, Some(thinking));
    }
    if let Some(budget) = &budget {
        budget.checkpoint(&mut candidate).map_err(|error| {
            HistoryError::internal(format!("Cannot preserve source model spend: {error}"))
        })?;
    }
    let (fork_id, mut state) = super::build_acp_session_with_budget(
        candidate,
        save_enabled,
        cwd.clone(),
        &options,
        Some(permission_client),
        budget.clone(),
    )
    .map_err(|error| HistoryError::internal(format!("Cannot build forked session: {error}")))?;
    state.mcp = super::mcp::prepare(&cwd, &state.global_dir, servers);
    if let (Some(agent), Some(mcp)) = (state.agent_session.as_mut(), state.mcp.as_ref()) {
        super::mcp::mount(agent.session_mut(), mcp);
    }
    super::planning::restore(&mut state, cx)
        .await
        .map_err(|error| {
            HistoryError::internal(format!("Cannot restore fork planning state: {error}"))
        })?;
    super::planning::initialize_launch(&mut state, &options, cx)
        .await
        .map_err(|error| {
            HistoryError::invalid(format!("Cannot initialize fork planning: {error}"))
        })?;
    super::boot_acp_extensions(&mut state, &options)
        .await
        .map_err(|error| {
            HistoryError::internal(format!("Cannot load fork ACP extensions: {error}"))
        })?;
    super::planning::initialize_models(&mut state, cx)
        .await
        .map_err(|error| {
            HistoryError::invalid(format!("Cannot select fork planning model: {error}"))
        })?;
    super::arm_acp_prewalk(&mut state, &options)
        .await
        .map_err(|error| HistoryError::invalid(format!("Cannot arm fork prewalk: {error}")))?;
    let fork_handle = state
        .agent_session
        .as_mut()
        .ok_or_else(HistoryError::busy)?;
    let mut candidate = OwnedMutexGuard::lock(fork_handle.session_store(), cx)
        .await
        .map_err(|_| HistoryError::internal("Fork history is unavailable"))?;
    // Capture the departing source's known writers, then bind the fork's own
    // native journal after its first save. Reconcile again from the prepared
    // source so a newly observed terminal bill cannot be lost during demotion.
    if let Some(budget) = &budget {
        let retained = budget.for_replacement(&candidate, true).map_err(|error| {
            HistoryError::internal(format!("Cannot bind fork model spend: {error}"))
        })?;
        retained.checkpoint(&mut candidate).map_err(|error| {
            HistoryError::internal(format!("Cannot checkpoint fork model spend: {error}"))
        })?;
    }
    if save_enabled {
        candidate.save().await.map_err(|error| {
            HistoryError::internal(format!("Cannot save forked session: {error}"))
        })?;
    }
    if let Some(budget) = &budget {
        let retained = budget.for_replacement(&candidate, true).map_err(|error| {
            HistoryError::internal(format!("Cannot retain fork model spend: {error}"))
        })?;
        retained.checkpoint(&mut candidate).map_err(|error| {
            HistoryError::internal(format!("Cannot reconcile fork model spend: {error}"))
        })?;
        if save_enabled {
            candidate.save().await.map_err(|error| {
                HistoryError::internal(format!("Cannot save reconciled fork model spend: {error}"))
            })?;
        }
        fork_handle
            .session_mut()
            .agent
            .set_cost_budget(Some(retained));
        fork_handle
            .session()
            .refresh_extension_completion_host_state();
    }
    let plan_notification = current_plan_update(&candidate).map(|update| {
        json_rpc_notification(
            "session/update",
            json!({ "sessionId": fork_id, "update": update }),
        )
    });
    drop(candidate);
    let response = session_setup_response(&fork_id, &state)
        .map_err(|error| HistoryError::internal(error.to_string()))?
        .ok_or_else(HistoryError::busy)?;
    let commands_notification = super::commands::for_state(&fork_id, &state);
    let state = Arc::new(Mutex::new(state));
    let mut registry = sessions
        .lock(cx)
        .await
        .map_err(|_| HistoryError::internal("Session registry is unavailable"))?;
    if registry.contains_key(&fork_id) {
        return Err(HistoryError::internal(
            "Fork session identity already exists",
        ));
    }
    if save_source && let Some(budget) = &budget {
        // This activates a shared receipt writer only; the source agent and
        // its work stay live. Complete every fallible preparation and await
        // before activation, then synchronously publish the new session.
        budget.retire_session(&source, cx.cx()).map_err(|error| {
            HistoryError::internal(format!("Cannot activate fork model spend: {error}"))
        })?;
    }
    registry.insert(fork_id, state);
    drop(registry);
    drop(source);
    drop(action_permit);
    drop(live);
    if let Some(notification) = plan_notification {
        send_line(out, notification).await?;
    }
    if let Some(notification) = commands_notification {
        send_line(out, notification).await?;
    }
    Ok(response)
}

/// Bounded backpressure without blocking an async worker on SyncSender::send.
/// The stdout writer owns I/O. A disconnected or stalled client never receives
/// a successful load response claiming that an incomplete replay was complete.
pub(super) async fn send_line(out: &AcpOutput, mut line: String) -> HistoryResult<()> {
    let send = async {
        loop {
            match out.try_send(line) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected(_)) => {
                    return Err(HistoryError::internal(
                        "ACP client disconnected during history delivery",
                    ));
                }
                Err(TrySendError::Full(unsent)) => line = unsent,
            }
            sleep(wall_now(), Duration::from_millis(5)).await;
        }
    };
    timeout(wall_now(), Duration::from_secs(30), Box::pin(send))
        .await
        .map_err(|_| {
            out.shared
                .fail("ACP client stalled during history delivery");
            HistoryError::internal("ACP client stalled during history delivery")
        })?
}

async fn send_update(out: &AcpOutput, id: &str, update: Value) -> HistoryResult<()> {
    send_line(
        out,
        json_rpc_notification(
            "session/update",
            json!({ "sessionId": id, "update": update }),
        ),
    )
    .await
}

/// Restore the last accepted task list on the selected branch, including an
/// explicitly empty list. Tool results in the transcript are not authoritative
/// state and must not overwrite a later persisted mutation during replay.
fn current_plan_update(session: &Session) -> Option<Value> {
    session
        .entries_for_current_path()
        .into_iter()
        .rev()
        .find_map(|entry| {
            let SessionEntry::Custom(custom) = entry else {
                return None;
            };
            if custom.custom_type != crate::todo::TODO_LIST_SCHEMA {
                return None;
            }
            let list =
                serde_json::from_value::<crate::todo::TodoList>(custom.data.clone()?).ok()?;
            Some(content::plan_update(&list))
        })
}

/// Use durable entries instead of provider context: compaction must not erase
/// earlier turns from the editor's history. A rewind remains an explicit marker
/// in this transcript; replay does not re-execute or restore its old effects.
async fn replay_session(session: &Session, id: &str, out: &AcpOutput) -> HistoryResult<()> {
    for entry in session.entries_for_current_path() {
        match entry {
            SessionEntry::Message(entry) => {
                if let Some(message) = session_message_to_model(&entry.message) {
                    replay_message(&message, id, out).await?;
                }
            }
            SessionEntry::Compaction(entry) => {
                replay_text(
                    "agent_message_chunk",
                    &format!("[Context compacted]\n{}", entry.summary),
                    id,
                    out,
                )
                .await?;
            }
            SessionEntry::BranchSummary(entry) => {
                replay_text(
                    "agent_message_chunk",
                    &format!("[Branch summary]\n{}", entry.summary),
                    id,
                    out,
                )
                .await?;
            }
            SessionEntry::Custom(entry) if entry.custom_type == "rewind" => {
                let summary = entry
                    .data
                    .as_ref()
                    .and_then(|data| data.get("summary"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                replay_text(
                    "agent_message_chunk",
                    &format!("[Conversation rewound]\n{summary}"),
                    id,
                    out,
                )
                .await?;
            }
            _ => {}
        }
    }
    Ok(())
}

async fn replay_text(kind: &str, text: &str, id: &str, out: &AcpOutput) -> HistoryResult<()> {
    send_update(
        out,
        id,
        json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } }),
    )
    .await
}

async fn replay_user_content(
    content: &UserContent,
    kind: &str,
    id: &str,
    out: &AcpOutput,
) -> HistoryResult<()> {
    match content {
        UserContent::Text(text) => replay_text(kind, text, id, out).await,
        UserContent::Blocks(blocks) => replay_blocks(blocks, kind, id, out).await,
    }
}

async fn replay_blocks(
    blocks: &[ContentBlock],
    kind: &str,
    id: &str,
    out: &AcpOutput,
) -> HistoryResult<()> {
    for block in blocks {
        // Use exactly the same media conversion as live tool results. Strip
        // only the tool-specific envelope, not the content or its ordering.
        for mut envelope in content::tool_result_content(std::slice::from_ref(block)) {
            let display = envelope
                .get_mut("content")
                .map(Value::take)
                .ok_or_else(|| HistoryError::internal("Invalid ACP display content envelope"))?;
            send_update(
                out,
                id,
                json!({ "sessionUpdate": kind, "content": display }),
            )
            .await?;
        }
    }
    Ok(())
}

async fn replay_message(message: &Message, id: &str, out: &AcpOutput) -> HistoryResult<()> {
    match message {
        Message::User(message) => {
            replay_user_content(&message.content, "user_message_chunk", id, out).await?;
        }
        Message::Assistant(message) => {
            for block in &message.content {
                match block {
                    ContentBlock::ToolCall(call) => {
                        send_update(
                            out,
                            id,
                            json!({
                                "sessionUpdate": "tool_call", "toolCallId": call.id,
                                "title": call.name, "kind": classify_tool_kind(&call.name),
                                "status": "pending", "rawInput": call.arguments,
                            }),
                        )
                        .await?;
                    }
                    ContentBlock::Thinking(thinking) => {
                        replay_text("agent_thought_chunk", &thinking.thinking, id, out).await?;
                    }
                    _ => {
                        replay_blocks(std::slice::from_ref(block), "agent_message_chunk", id, out)
                            .await?;
                    }
                }
            }
        }
        Message::ToolResult(message) => {
            send_update(
                out,
                id,
                json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": message.tool_call_id,
                    "title": message.tool_name, "kind": classify_tool_kind(&message.tool_name),
                    "status": if message.is_error { "failed" } else { "completed" },
                    "content": content::tool_result_content(&message.content),
                }),
            )
            .await?;
            if let Some(update) = content::interim_response_update(
                &message.tool_name,
                message.is_error,
                message.details.as_ref(),
            ) {
                send_update(out, id, update).await?;
            }
        }
        Message::Custom(message) if message.display => {
            // Native custom messages carry plain text, not UserContent blocks.
            replay_text("agent_message_chunk", &message.content, id, out).await?;
        }
        Message::Custom(_) => {}
    }
    Ok(())
}

const CATALOG_PAGE_SIZE: usize = 50;
const MAX_CURSOR_BYTES: usize = 4096;

#[derive(Debug)]
struct CatalogRow {
    id: String,
    cwd: PathBuf,
    title: Option<String>,
    updated_ms: i64,
}

impl CatalogRow {
    fn to_value(&self) -> Value {
        let mut row = json!({ "sessionId": self.id, "cwd": self.cwd });
        if let Some(title) = self.title.as_deref() {
            // Titles are display labels, not a channel for terminal controls
            // or unbounded session content. Do not expose the backing path.
            let title: String = title
                .chars()
                .filter(|ch| {
                    !ch.is_control()
                        && !matches!(ch,
                    '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
                .take(256)
                .collect();
            if !title.trim().is_empty() {
                row["title"] = json!(title);
            }
        }
        if let Some(timestamp) =
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(self.updated_ms)
        {
            row["updatedAt"] = json!(timestamp.to_rfc3339());
        }
        row
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CatalogCursor {
    version: u8,
    scope: String,
    updated_ms: i64,
    id: String,
}

fn catalog_scope(root: Option<&Path>, cwd: Option<&Path>) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"pi:acp:session-list:v1\0");
    for path in [root, cwd] {
        hash.update([u8::from(path.is_some())]);
        if let Some(path) = path {
            let path = path.to_string_lossy();
            hash.update(u64::try_from(path.len()).unwrap_or(u64::MAX).to_be_bytes());
            hash.update(path.as_bytes());
        }
    }
    crate::package_manager::hex_encode(&hash.finalize())
}

fn decode_cursor(params: &Value, scope: &str) -> HistoryResult<Option<CatalogCursor>> {
    let raw = match params.get("cursor") {
        None | Some(Value::Null) => return Ok(None),
        Some(raw) => raw,
    };
    let raw = raw
        .as_str()
        .filter(|value| !value.is_empty() && value.len() <= MAX_CURSOR_BYTES)
        .ok_or_else(|| HistoryError::invalid("Invalid session-list cursor"))?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| HistoryError::invalid("Invalid session-list cursor"))?;
    let cursor: CatalogCursor = serde_json::from_slice(&bytes)
        .map_err(|_| HistoryError::invalid("Invalid session-list cursor"))?;
    if cursor.version != 1
        || cursor.scope != scope
        || cursor.id.is_empty()
        || cursor.id.len() > 1024
    {
        return Err(HistoryError::invalid(
            "Session-list cursor is invalid for this workspace or session root",
        ));
    }
    Ok(Some(cursor))
}

/// Keyset pagination, not an offset into a changing catalog. A new session
/// arriving ahead of the cursor cannot shift old rows onto the wrong page.
fn catalog_page(
    mut rows: Vec<CatalogRow>,
    cursor: Option<&CatalogCursor>,
    scope: &str,
) -> HistoryResult<Value> {
    rows.sort_by(|left, right| {
        right
            .updated_ms
            .cmp(&left.updated_ms)
            .then_with(|| left.id.cmp(&right.id))
    });
    if let Some(cursor) = cursor {
        rows.retain(|row| {
            row.updated_ms < cursor.updated_ms
                || (row.updated_ms == cursor.updated_ms && row.id > cursor.id)
        });
    }
    let has_more = rows.len() > CATALOG_PAGE_SIZE;
    rows.truncate(CATALOG_PAGE_SIZE);
    let mut result =
        json!({ "sessions": rows.iter().map(CatalogRow::to_value).collect::<Vec<_>>() });
    if has_more && let Some(last) = rows.last() {
        let cursor = CatalogCursor {
            version: 1,
            scope: scope.to_string(),
            updated_ms: last.updated_ms,
            id: last.id.clone(),
        };
        let bytes = serde_json::to_vec(&cursor).map_err(|error| {
            HistoryError::internal(format!("Cannot encode session-list cursor: {error}"))
        })?;
        result["nextCursor"] =
            json!(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes));
    }
    Ok(result)
}

/// Live sessions and disk history share one catalog. Discovery does not
/// construct providers, replay messages, or switch the client's session.
pub(super) async fn list(
    params: &Value,
    options: &AcpOptions,
    sessions: &AcpSessionsMap,
    cx: &AgentCx,
) -> HistoryResult<Value> {
    let filter = match params.get("cwd") {
        None | Some(Value::Null) => None,
        Some(_) => Some(requested_cwd(params)?),
    };
    let root = options
        .session_dir
        .as_deref()
        .map(Path::canonicalize)
        .transpose();
    let root = match root {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(HistoryError::internal(format!(
                "Cannot access configured session directory: {error}"
            )));
        }
    };
    let scope = catalog_scope(root.as_deref(), filter.as_deref());
    let cursor = decode_cursor(params, &scope)?;
    let mut rows = HashMap::<String, CatalogRow>::new();
    if let Some(root) = root.as_deref() {
        let mut paths = HashSet::new();
        for meta in saved_catalog(root).await? {
            if meta.id.trim().is_empty() || meta.id.len() > 1024 {
                continue;
            }
            // Cached metadata is only a discovery hint, not permission to
            // expose sessions reached by a symlink outside the configured root.
            let Ok(path) = Path::new(&meta.path).canonicalize() else {
                continue;
            };
            if !path.starts_with(root)
                || !path.is_file()
                || crate::session::ensure_session_file_readable(&path).is_err()
                || !paths.insert(path)
            {
                continue;
            }
            let Ok(cwd) = Path::new(&meta.cwd).canonicalize() else {
                continue;
            };
            if !cwd.is_dir() || filter.as_ref().is_some_and(|filter| filter != &cwd) {
                continue;
            }
            if rows.contains_key(&meta.id) {
                return Err(HistoryError::invalid(
                    "Ambiguous sessionId in saved catalog; multiple stores require resolution",
                ));
            }
            rows.insert(
                meta.id.clone(),
                CatalogRow {
                    id: meta.id,
                    cwd,
                    title: meta.name,
                    updated_ms: meta.last_modified_ms,
                },
            );
        }
    }
    let entries = {
        let guard = sessions
            .lock(cx)
            .await
            .map_err(|_| HistoryError::internal("Session registry is unavailable"))?;
        guard
            .iter()
            .map(|(id, state)| (id.clone(), Arc::clone(state)))
            .collect::<Vec<_>>()
    };
    for (id, state) in entries {
        let state = OwnedMutexGuard::lock(state, cx)
            .await
            .map_err(|_| HistoryError::internal("Session state is unavailable"))?;
        let cwd = state
            .cwd
            .canonicalize()
            .map_err(|_| HistoryError::internal("Live session workspace is unavailable"))?;
        if filter.as_ref().is_some_and(|filter| filter != &cwd) {
            continue;
        }
        let mut row = rows.remove(&id).unwrap_or_else(|| CatalogRow {
            id: id.clone(),
            cwd: cwd.clone(),
            title: None,
            updated_ms: i64::MIN,
        });
        row.cwd = cwd;
        if let Some(agent) = state.agent_session.as_ref() {
            let session = OwnedMutexGuard::lock(agent.session_store(), cx)
                .await
                .map_err(|_| HistoryError::internal("Live session metadata is unavailable"))?;
            row.title = session.entries.iter().rev().find_map(|entry| match entry {
                SessionEntry::SessionInfo(info) => info.name.clone(),
                _ => None,
            });
            let latest = std::iter::once(session.header.timestamp.as_str())
                .chain(
                    session
                        .entries
                        .iter()
                        .map(|entry| entry.base().timestamp.as_str()),
                )
                .filter_map(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|timestamp| timestamp.timestamp_millis())
                .max();
            if let Some(latest) = latest {
                row.updated_ms = row.updated_ms.max(latest);
            }
        }
        // A prompt temporarily takes the agent out of this state. Keep its
        // catalog row visible and retain any known saved metadata while busy.
        rows.insert(id, row);
    }
    catalog_page(rows.into_values().collect(), cursor.as_ref(), &scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{AuthCredential, AuthStorage};
    use crate::model::{AssistantMessage, StopReason, TextContent, Usage, UserMessage};
    use crate::session::SessionStoreKind;
    use asupersync::runtime::RuntimeBuilder;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU64;

    fn user(text: &str) -> Message {
        Message::User(UserMessage {
            content: UserContent::Text(text.into()),
            timestamp: 1,
        })
    }

    fn assistant(text: &str) -> Message {
        Message::assistant(AssistantMessage {
            content: vec![ContentBlock::Text(TextContent::new(text))],
            api: "anthropic-messages".into(),
            provider: "anthropic".into(),
            model: "claude-sonnet-4-5".into(),
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            stop_details: None,
            error_message: None,
            timestamp: 2,
        })
    }

    fn fixture(root: &Path, cwd: &Path) -> Session {
        let mut session =
            Session::create_with_dir_and_store(Some(root.into()), SessionStoreKind::Jsonl);
        session.header.cwd = cwd.display().to_string();
        session.set_model_header(
            Some("anthropic".into()),
            Some("claude-sonnet-4-5".into()),
            Some("off".into()),
        );
        session.append_model_message(user("Remember this conversation"));
        session.append_model_message(assistant("Preserved answer"));
        session
    }

    fn test_options(root: &Path, handle: asupersync::runtime::RuntimeHandle) -> AcpOptions {
        let mut auth = AuthStorage::load(root.join("auth.json")).unwrap();
        auth.set(
            "anthropic",
            AuthCredential::ApiKey {
                key: "not-a-live-key".into(),
            },
        );
        let registry = crate::models::ModelRegistry::load(&auth, None);
        let entry = registry.find("anthropic", "claude-sonnet-4-5").unwrap();
        AcpOptions {
            settings_source: None,
            workspace_trust_guard: None,
            launch: crate::acp::AcpLaunchOptions::default(),
            config: crate::config::Config::default(),
            available_models: vec![entry],
            model_registry: registry,
            auth,
            runtime_handle: handle,
            oauth_refresh_failures: Vec::new(),
            session_dir: Some(root.into()),
            skills_prompt: None,
        }
    }

    fn fork_client(out: &AcpOutput, cx: &AgentCx) -> AcpPermissionClient {
        AcpPermissionClient {
            out_tx: out.clone(),
            pending: Arc::clone(&out.shared.pending_permissions),
            request_counter: Arc::new(AtomicU64::new(0)),
            timeout: Duration::from_secs(1),
            cx: cx.clone(),
        }
    }

    async fn bounded_fork<F: std::future::Future>(work: F) -> F::Output {
        timeout(wall_now(), Duration::from_secs(30), Box::pin(work))
            .await
            .expect("ACP fork lifecycle watchdog expired")
    }

    #[test]
    fn task_plan_load_and_resume_restore_only_the_selected_branch() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(bounded_fork(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut saved = fixture(root.path(), &cwd);
            let selected = saved.append_custom_entry(
                crate::todo::TODO_LIST_SCHEMA.into(),
                Some(json!({ "phases": [{ "name": "Delivery", "tasks": [
                    { "content": "Implement", "state": "done" },
                    { "content": "Verify", "state": "in_progress" },
                ] }] })),
            );
            saved.append_custom_entry(
                crate::todo::TODO_LIST_SCHEMA.into(),
                Some(json!({ "phases": [{ "tasks": [
                    { "content": "Abandoned branch", "state": "in_progress" },
                ] }] })),
            );
            assert!(saved.navigate_to(&selected));
            saved.append_model_message(user("Continue the selected plan"));
            // Native todo ignores invalid custom entries rather than clearing
            // an earlier accepted list; ACP must make the same selection.
            saved.append_custom_entry(crate::todo::TODO_LIST_SCHEMA.into(), Some(json!({})));
            saved.save().await.unwrap();
            let path = saved.path.as_ref().unwrap();
            let before = std::fs::read(path).unwrap();
            let options = test_options(root.path(), runtime.handle());
            let cx = AgentCx::for_testing();
            let (tx, rx) = std::sync::mpsc::sync_channel(32);
            let out = AcpOutput::new(tx);
            let client = fork_client(&out, &cx);
            let sessions = Arc::new(Mutex::new(HashMap::new()));
            let params = json!({ "sessionId": saved.header.id, "cwd": cwd, "mcpServers": [] });
            let expected = json!({ "sessionUpdate": "plan", "entries": [
                { "content": "Delivery: Implement", "priority": "medium", "status": "completed" },
                { "content": "Delivery: Verify", "priority": "medium", "status": "in_progress" },
            ] });
            // First load is cold; subsequent resume uses the existing owner
            // and restores the same current plan without replaying messages.
            for replay in [true, false] {
                load(&params, &options, &client, &sessions, &cx, &out, replay)
                    .await
                    .unwrap();
                let notifications = rx
                    .try_iter()
                    .map(|line| serde_json::from_str::<Value>(&line).unwrap())
                    .collect::<Vec<_>>();
                let plans = notifications
                    .iter()
                    .filter(|line| line["params"]["update"]["sessionUpdate"] == "plan")
                    .collect::<Vec<_>>();
                assert_eq!(plans.len(), 1);
                assert_eq!(plans[0]["params"]["sessionId"], saved.header.id);
                assert_eq!(plans[0]["params"]["update"], expected);
                assert_eq!(notifications.len(), if replay { 5 } else { 2 });
                assert_eq!(
                    notifications.last().unwrap()["params"]["update"]["sessionUpdate"],
                    "available_commands_update"
                );
                assert!(
                    !serde_json::to_string(&notifications)
                        .unwrap()
                        .contains("Abandoned branch")
                );
            }
            assert_eq!(
                std::fs::read(path).unwrap(),
                before,
                "restore must not rewrite history"
            );
        }));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn forked_todo_tools_own_independent_lists_and_resume_empty_replacements() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(bounded_fork(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut options = test_options(root.path(), runtime.handle());
            options.launch.tools = Some("todo".into());
            options.launch.no_context_files = true;
            let (source_id, source_state) = build_acp_session(
                fixture(root.path(), &cwd), true, cwd.clone(), &options, None,
            ).unwrap();
            let source_handle = source_state.agent_session.as_ref().unwrap();
            let source_store = source_handle.session_store();
            let source_tools = source_handle.session().agent.shared_tools().snapshot();
            let source_todo = source_tools.get("todo").expect("native ACP todo registration");
            source_todo.execute("init", json!({ "op": "init", "tasks": ["Keep source task"] }), None)
                .await.unwrap();
            let source_state = Arc::new(Mutex::new(source_state));
            let sessions = Arc::new(Mutex::new(HashMap::from([
                (source_id.clone(), source_state),
            ])));
            let cx = AgentCx::for_testing();
            let (tx, rx) = std::sync::mpsc::sync_channel(16);
            let out = AcpOutput::new(tx);
            let client = fork_client(&out, &cx);
            let response = fork(
                &json!({ "sessionId": source_id, "cwd": cwd, "mcpServers": [] }),
                &options, &client, &sessions, &cx, &out,
            ).await.unwrap();
            let fork_id = response["sessionId"].as_str().unwrap();
            let notifications = rx.try_iter()
                .map(|line| serde_json::from_str::<Value>(&line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(notifications.len(), 2, "fork restores plan and native commands without transcript replay");
            assert_eq!(notifications[0]["params"]["sessionId"], fork_id);
            assert_eq!(notifications[0]["params"]["update"], json!({
                "sessionUpdate": "plan", "entries": [
                    { "content": "Keep source task", "priority": "medium", "status": "in_progress" },
                ],
            }));
            let fork_state = sessions.lock(&cx).await.unwrap().get(fork_id).unwrap().clone();
            let (fork_store, fork_tools) = {
                let state = fork_state.lock(&cx).await.unwrap();
                let handle = state.agent_session.as_ref().unwrap();
                (handle.session_store(), handle.session().agent.shared_tools().snapshot())
            };
            assert!(!Arc::ptr_eq(&source_store, &fork_store));
            let fork_todo = fork_tools.get("todo").unwrap();
            fork_todo.execute("remove", json!({ "op": "rm", "task": "Keep source task" }), None)
                .await.unwrap();
            let source_view = source_todo.execute("view", json!({ "op": "view" }), None)
                .await.unwrap();
            assert_eq!(source_view.details.unwrap()["list"]["phases"][0]["tasks"][0]["content"], "Keep source task");
            fork_store.lock(&cx).await.unwrap().save().await.unwrap();

            let cold_sessions = Arc::new(Mutex::new(HashMap::new()));
            load(
                &json!({ "sessionId": fork_id, "cwd": cwd, "mcpServers": [] }),
                &options, &client, &cold_sessions, &cx, &out, false,
            ).await.unwrap();
            let notifications = rx.try_iter()
                .map(|line| serde_json::from_str::<Value>(&line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(notifications.len(), 2);
            assert_eq!(notifications[0]["params"]["sessionId"], fork_id);
            assert_eq!(notifications[0]["params"]["update"], json!({
                "sessionUpdate": "plan", "entries": [],
            }));
            let restored = cold_sessions.lock(&cx).await.unwrap().get(fork_id).unwrap().clone();
            let tools = restored.lock(&cx).await.unwrap().agent_session.as_ref().unwrap()
                .session().agent.shared_tools().snapshot();
            let view = tools.get("todo").unwrap().execute("restored-view", json!({ "op": "view" }), None)
                .await.unwrap();
            assert_eq!(view.details.unwrap()["list"]["phases"][0]["tasks"], json!([]));
        }));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn restored_and_forked_acp_sessions_resolve_workspace_trust_again() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(bounded_fork(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let global_dir = root.path().join("global");
            let launch_cwd = root.path().join("launch");
            std::fs::create_dir_all(&global_dir).unwrap();
            std::fs::create_dir_all(&launch_cwd).unwrap();
            std::fs::create_dir_all(cwd.join(".pi")).unwrap();
            let settings = cwd.join(".pi/settings.json");
            std::fs::write(&settings, r#"{"tools":{"enableGithub":true}}"#).unwrap();
            let surface = crate::workspace_trust::WorkspaceTrustSurface::scan(&cwd)
                .unwrap()
                .unwrap();
            let mut trust = crate::workspace_trust::WorkspaceTrustStore::load(
                &global_dir.join(crate::workspace_trust::TRUST_STORE_FILE),
            );
            trust
                .record(
                    &crate::workspace_trust::workspace_key(&cwd),
                    &surface.digest,
                    crate::workspace_trust::TrustDecision::Trusted,
                )
                .unwrap();
            let mut options = test_options(root.path(), runtime.handle());
            options.config = serde_json::from_value(json!({
                "tools": {
                    "enableEval": true,
                    "enableGithub": true,
                    "enableSecurityScan": true,
                    "enableSubagent": true
                }
            }))
            .unwrap();
            options.settings_source = Some(super::super::AcpSettingsSource {
                global_dir: global_dir.clone(),
                config_override: None,
                workspace_trust_env: None,
                launch_cwd,
            });
            options.launch.no_context_files = true;
            options.launch.system_prompt = Some("ACP saved workspace fixture".into());
            let mut saved = fixture(root.path(), &cwd);
            saved.save().await.unwrap();
            let id = saved.header.id.clone();
            let params = json!({ "sessionId": id, "cwd": cwd, "mcpServers": [] });
            let sessions = Arc::new(Mutex::new(HashMap::new()));
            let cx = AgentCx::for_testing();
            let (tx, _rx) = std::sync::mpsc::sync_channel(64);
            let out = AcpOutput::new(tx);
            let client = fork_client(&out, &cx);
            load(&params, &options, &client, &sessions, &cx, &out, false)
                .await
                .unwrap();
            let original = sessions.lock(&cx).await.unwrap().get(&id).unwrap().clone();
            {
                let state = original.lock(&cx).await.unwrap();
                let agent = state.agent_session.as_ref().unwrap();
                assert!(agent.has_tool("github"));
                for name in ["eval", "security_scan", "subagent"] {
                    assert!(!agent.has_tool(name), "launch workspace leaked {name}");
                }
                assert_eq!(state.global_dir, global_dir);
            }

            std::fs::write(&settings, r#"{"tools":{"enableGithub":false}}"#).unwrap();
            // Reattachment preserves a live session's original admission.
            load(&params, &options, &client, &sessions, &cx, &out, false)
                .await
                .unwrap();
            let reattached = sessions.lock(&cx).await.unwrap().get(&id).unwrap().clone();
            assert!(Arc::ptr_eq(&original, &reattached));
            assert!(
                reattached
                    .lock(&cx)
                    .await
                    .unwrap()
                    .agent_session
                    .as_ref()
                    .unwrap()
                    .has_tool("github")
            );

            let forked = fork(&params, &options, &client, &sessions, &cx, &out)
                .await
                .unwrap();
            let fork_id = forked["sessionId"].as_str().unwrap();
            let fork_state = sessions
                .lock(&cx)
                .await
                .unwrap()
                .get(fork_id)
                .unwrap()
                .clone();
            {
                let state = fork_state.lock(&cx).await.unwrap();
                let agent = state.agent_session.as_ref().unwrap();
                for name in ["eval", "github", "security_scan", "subagent"] {
                    assert!(!agent.has_tool(name), "untrusted fork gained {name}");
                }
                assert_eq!(state.global_dir, global_dir);
            }
            // A cold reopen re-evaluates the changed digest too.
            let cold_sessions = Arc::new(Mutex::new(HashMap::new()));
            load(&params, &options, &client, &cold_sessions, &cx, &out, false)
                .await
                .unwrap();
            let cold = cold_sessions
                .lock(&cx)
                .await
                .unwrap()
                .get(&id)
                .unwrap()
                .clone();
            {
                let cold = cold.lock(&cx).await.unwrap();
                for name in ["eval", "github", "security_scan", "subagent"] {
                    assert!(!cold.agent_session.as_ref().unwrap().has_tool(name));
                }
            }
            assert!(
                original
                    .lock(&cx)
                    .await
                    .unwrap()
                    .agent_session
                    .as_ref()
                    .unwrap()
                    .has_tool("github")
            );
        }));
    }

    #[test]
    #[allow(clippy::float_cmp)] // Exact quarter-dollar fixtures distinguish finalized and pending charges.
    fn live_fork_keeps_source_active_and_recovers_late_shared_cost_after_cold_reopen() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(bounded_fork(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let attached_elsewhere = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut options = test_options(root.path(), runtime.handle());
            options.launch.no_tools = true;
            options.launch.no_context_files = true;
            options.launch.max_cost = Some(2.0);
            let budget = crate::cost::CostBudget::new(None, Some(2.0), 0.0).unwrap();
            budget.record(0.25).unwrap();
            let mut outstanding = budget.start_attempt().unwrap();
            outstanding.observe(0.5).unwrap();
            let mut source = fixture(root.path(), &cwd);
            let leaf = source.leaf_id().unwrap().to_string();
            crate::session_workdir::attach_session_workdir(&mut source, attached_elsewhere.path()).unwrap();
            assert!(source.navigate_to(&leaf));
            let original_messages = serde_json::to_value(source.to_messages_for_current_path()).unwrap();
            let (source_id, mut source) = super::super::build_acp_session_with_budget(
                source, true, cwd.clone(), &options, None, Some(budget.clone()),
            ).unwrap();
            let source_servers = super::super::mcp::parse_servers(
                &json!({ "mcpServers": [{ "name": "source-only", "command": std::env::current_exe().unwrap() }] }),
                &cwd, false,
            ).unwrap().unwrap();
            source.mcp = super::super::mcp::prepare(&cwd, root.path(), source_servers);
            let source_mcp = source.mcp.clone().unwrap();
            let source_store = source.agent_session.as_ref().unwrap().session_store();
            let source = Arc::new(Mutex::new(source));
            let sessions = Arc::new(Mutex::new(HashMap::from([(source_id.clone(), Arc::clone(&source))])));
            let cx = AgentCx::for_testing();
            let (tx, rx) = std::sync::mpsc::sync_channel(16);
            let out = AcpOutput::new(tx);
            let client = fork_client(&out, &cx);
            let response = fork(
                &json!({ "sessionId": source_id, "cwd": cwd, "mcpServers": [{ "name": "fork-only", "command": std::env::current_exe().unwrap() }] }),
                &options, &client, &sessions, &cx, &out,
            ).await.unwrap();
            let fork_id = response["sessionId"].as_str().unwrap();
            assert_ne!(fork_id, source_id);
            assert!(response.get("resumed").is_none());
            assert_eq!(response["configOptions"][0]["currentValue"], "anthropic/claude-sonnet-4-5");
            assert_eq!(response["configOptions"][1]["currentValue"], "off");
            let fork_state = sessions.lock(&cx).await.unwrap().get(fork_id).unwrap().clone();
            let (fork_path, fork_budget) = {
                let state = fork_state.lock(&cx).await.unwrap();
                let handle = state.agent_session.as_ref().unwrap();
                let fork_mcp = state.mcp.as_ref().unwrap();
                assert!(!Arc::ptr_eq(&source_mcp, fork_mcp));
                assert_eq!(fork_mcp.manager.list()[0].name, "fork-only");
                assert_eq!(source_mcp.manager.list()[0].name, "source-only");
                assert!(handle.session().agent.approval_state().is_none());
                let fork_budget = handle.session().agent.cost_budget().unwrap().clone();
                assert!(fork_budget.same_tree(&budget));
                assert_eq!(fork_budget.spent(), 0.25);
                assert_eq!(fork_budget.snapshot().pending, 0.5);
                let stored = OwnedMutexGuard::lock(handle.session_store(), &cx).await.unwrap();
                assert_eq!(serde_json::to_value(stored.to_messages_for_current_path()).unwrap(), original_messages);
                assert_eq!(crate::session_workdir::require_session_workdir(&stored).unwrap(), cwd);
                let path = stored.path.clone().expect("fork saved before admission");
                assert!(path.is_file());
                (path, fork_budget)
            };
            let source_path = {
                let stored = source_store.lock(&cx).await.unwrap();
                assert_eq!(serde_json::to_value(stored.to_messages_for_current_path()).unwrap(), original_messages);
                assert_eq!(crate::session_workdir::require_session_workdir(&stored).unwrap(), attached_elsewhere.path().canonicalize().unwrap());
                stored.path.clone().unwrap()
            };
            {
                let state = source.lock(&cx).await.unwrap();
                state.agent_session.as_ref().unwrap().session().ensure_provider_reentry_allowed().unwrap();
            }
            // The live source has never run a prompt. Fork acknowledgement
            // must still leave a durable registration, not just a prospective
            // reference that cold reopen may treat as optional.
            let saved_source = Session::open(source_path.to_str().unwrap()).await.unwrap();
            let receipt = saved_source.entries.iter().rev().find_map(|entry| match entry {
                SessionEntry::Custom(entry) if entry.custom_type == "cost_budget" => entry.data.as_ref(),
                _ => None,
            }).unwrap();
            assert_eq!(receipt["lateRegistered"], true);
            drop(saved_source);
            // Continuing source work is charged to the fork immediately.
            budget.record(0.5).unwrap();
            assert_eq!(fork_budget.spent(), 0.75);
            let source_bytes = std::fs::read(&source_path).unwrap();
            let fork_bytes = std::fs::read(&fork_path).unwrap();
            let updates = rx.try_iter().map(|line| serde_json::from_str::<Value>(&line).unwrap()).collect::<Vec<_>>();
            assert_eq!(updates.len(), 1, "fork emits configuration, not replay or a provider turn");
            assert_eq!(updates[0]["params"]["sessionId"], fork_id);
            assert_eq!(updates[0]["params"]["update"]["sessionUpdate"], "available_commands_update");
            sessions.lock(&cx).await.unwrap().clear();
            drop(source);
            drop(fork_state);
            drop(source_store);
            drop(source_mcp);
            drop(fork_budget);
            drop(budget);
            // Only the actual provider attempt retains the old account now.
            outstanding.finish(1.25).unwrap();
            drop(outstanding);
            assert_eq!(std::fs::read(&source_path).unwrap(), source_bytes);
            assert_eq!(std::fs::read(&fork_path).unwrap(), fork_bytes);
            let cold = Session::open(fork_path.to_str().unwrap()).await.unwrap();
            let recovered = crate::cost::resolve_budget(&cold, None, None, Some(2.0), None).unwrap().unwrap();
            assert_eq!(recovered.spent(), 2.0);
            assert!(matches!(recovered.admit(), Err(crate::error::Error::CostCap { spent: 2.0, cap: 2.0 })));
            let cold_source = Session::open(source_path.to_str().unwrap()).await.unwrap();
            let source_cost = crate::cost::resolve_budget(&cold_source, None, None, Some(2.0), None).unwrap().unwrap();
            assert_eq!(source_cost.spent(), 2.0);
            assert!(matches!(source_cost.admit(), Err(crate::error::Error::CostCap { .. })));
        }));
    }

    #[test]
    fn cold_fork_preserves_selected_context_without_mutating_source_or_inheriting_extra_roots() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(bounded_fork(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let extra = tempfile::tempdir().unwrap();
            let original_cwd = project.path().canonicalize().unwrap();
            let cwd = extra.path().canonicalize().unwrap();
            let mut source = fixture(root.path(), &original_cwd);
            let selected = source.leaf_id().unwrap().to_string();
            source.append_model_message(user("omitted sibling"));
            assert!(source.navigate_to(&selected));
            source.set_additional_roots(std::slice::from_ref(&original_cwd));
            crate::session_workdir::attach_session_workdir(&mut source, &cwd).unwrap();
            assert!(
                source.navigate_to(&selected),
                "attachment is outside the selected branch"
            );
            source.save().await.unwrap();
            let path = source.path.clone().unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let mut options = test_options(root.path(), runtime.handle());
            options.launch.no_tools = true;
            options.launch.no_context_files = true;
            options.launch.provider = Some("must-not-override-saved-model".into());
            options.launch.model = Some("not-selected".into());
            let sessions = Arc::new(Mutex::new(HashMap::new()));
            let cx = AgentCx::for_testing();
            let (tx, rx) = std::sync::mpsc::sync_channel(8);
            let out = AcpOutput::new(tx);
            let client = fork_client(&out, &cx);
            assert_eq!(
                fork(
                    &json!({ "sessionId": source.header.id, "cwd": original_cwd }),
                    &options,
                    &client,
                    &sessions,
                    &cx,
                    &out,
                )
                .await
                .unwrap_err()
                .code,
                SESSION_NOT_FOUND,
                "original provenance is not the active workspace"
            );
            let response = fork(
                &json!({ "sessionId": source.header.id, "cwd": cwd }),
                &options,
                &client,
                &sessions,
                &cx,
                &out,
            )
            .await
            .unwrap();
            let id = response["sessionId"].as_str().unwrap();
            assert_ne!(id, source.header.id);
            assert_eq!(
                sessions.lock(&cx).await.unwrap().len(),
                1,
                "cold source is not activated"
            );
            let restored = open_saved_session(id, &cwd, options.session_dir.as_deref())
                .await
                .unwrap();
            assert_eq!(restored.header.parent_session.as_deref(), path.to_str());
            assert_eq!(restored.header.cwd, original_cwd.to_str().unwrap());
            assert_eq!(
                crate::session_workdir::require_session_workdir(&restored).unwrap(),
                cwd
            );
            assert!(restored.additional_roots().is_empty());
            assert_eq!(
                serde_json::to_value(restored.to_messages_for_current_path()).unwrap(),
                serde_json::to_value(source.to_messages_for_current_path()).unwrap()
            );
            assert_eq!(
                restored.to_messages_for_current_path().len(),
                2,
                "include the selected assistant leaf"
            );
            assert_eq!(
                restored.effective_model_for_current_path(),
                source.effective_model_for_current_path()
            );
            assert_eq!(
                restored
                    .effective_thinking_level_for_current_path()
                    .as_deref(),
                Some("off")
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            let updates = rx
                .try_iter()
                .map(|line| serde_json::from_str::<Value>(&line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                updates.len(),
                1,
                "fork publishes configuration, not replayed messages"
            );
            assert_eq!(updates[0]["params"]["sessionId"], id);
            assert_eq!(
                updates[0]["params"]["update"]["sessionUpdate"],
                "available_commands_update"
            );
        }));
    }

    #[test]
    fn fork_rejects_busy_quarantined_invalid_and_unsavable_sources_before_admission() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(bounded_fork(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let other = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut options = test_options(root.path(), runtime.handle());
            options.launch.no_tools = true;
            options.launch.no_context_files = true;
            options.session_dir = None;
            let (id, state) = build_acp_session(
                fixture(root.path(), &cwd),
                false,
                cwd.clone(),
                &options,
                None,
            )
            .unwrap();
            let provider_gate = state
                .agent_session
                .as_ref()
                .unwrap()
                .session()
                .provider_admission_gate();
            let source_store = state.agent_session.as_ref().unwrap().session_store();
            let sessions = Arc::new(Mutex::new(HashMap::from([(
                id.clone(),
                Arc::new(Mutex::new(state)),
            )])));
            let cx = AgentCx::for_testing();
            let (tx, _rx) = std::sync::mpsc::sync_channel(8);
            let out = AcpOutput::new(tx);
            let client = fork_client(&out, &cx);
            let params = json!({ "sessionId": id, "cwd": cwd });
            let (abort, _signal) = super::super::AbortHandle::new();
            let reserved = out.begin_prompt(id.clone(), abort).unwrap();
            assert_eq!(
                fork(&params, &options, &client, &sessions, &cx, &out)
                    .await
                    .unwrap_err()
                    .code,
                PROMPT_IN_PROGRESS
            );
            drop(reserved);
            provider_gate.block("unacknowledged source transition".into());
            let error = fork(&params, &options, &client, &sessions, &cx, &out)
                .await
                .unwrap_err();
            assert_eq!(error.code, INTERNAL_ERROR);
            assert!(error.message.contains("quarantined"));
            provider_gate.clear();
            for invalid in [
                json!({ "sessionId": id, "cwd": other.path() }),
                json!({ "sessionId": id, "cwd": cwd, "additionalDirectories": [other.path()] }),
                json!({ "sessionId": id, "cwd": cwd, "additionalDirectories": "not-an-array" }),
                json!({ "sessionId": id, "cwd": cwd, "mcpServers": [{ "command": "never-run" }] }),
            ] {
                assert_eq!(
                    fork(&invalid, &options, &client, &sessions, &cx, &out)
                        .await
                        .unwrap_err()
                        .code,
                    INVALID_PARAMS
                );
            }
            let blocked_root = root.path().join("not-a-directory");
            std::fs::write(&blocked_root, "occupied").unwrap();
            options.session_dir = Some(blocked_root);
            assert_eq!(
                fork(&params, &options, &client, &sessions, &cx, &out)
                    .await
                    .unwrap_err()
                    .code,
                INTERNAL_ERROR
            );
            assert_eq!(sessions.lock(&cx).await.unwrap().len(), 1);
            let source = source_store.lock(&cx).await.unwrap();
            assert!(source.path.is_none());
            assert_eq!(source.to_messages_for_current_path().len(), 2);
        }));
    }

    fn catalog_fixture(count: usize) -> Vec<CatalogRow> {
        (0..count)
            .rev()
            .map(|index| CatalogRow {
                id: format!("session-{index:03}"),
                cwd: PathBuf::from("/workspace"),
                title: Some(format!("Conversation {index}")),
                updated_ms: 1000,
            })
            .collect()
    }

    #[test]
    fn catalog_pagination_keeps_older_rows_when_a_new_session_arrives() {
        let scope = catalog_scope(None, Some(Path::new("/workspace")));
        let first = catalog_page(catalog_fixture(105), None, &scope).unwrap();
        assert_eq!(first["sessions"].as_array().unwrap().len(), 50);
        assert_eq!(first["sessions"][0]["sessionId"], "session-000");
        assert_eq!(first["sessions"][49]["sessionId"], "session-049");
        let cursor = decode_cursor(&json!({ "cursor": first["nextCursor"] }), &scope)
            .unwrap()
            .unwrap();
        let mut changed = catalog_fixture(105);
        changed.push(CatalogRow {
            id: "newer-session".into(),
            cwd: PathBuf::from("/workspace"),
            title: None,
            updated_ms: 2000,
        });
        let second = catalog_page(changed, Some(&cursor), &scope).unwrap();
        assert_eq!(second["sessions"].as_array().unwrap().len(), 50);
        assert_eq!(second["sessions"][0]["sessionId"], "session-050");
        assert_eq!(second["sessions"][49]["sessionId"], "session-099");
        let cursor = decode_cursor(&json!({ "cursor": second["nextCursor"] }), &scope)
            .unwrap()
            .unwrap();
        let third = catalog_page(catalog_fixture(105), Some(&cursor), &scope).unwrap();
        assert_eq!(third["sessions"].as_array().unwrap().len(), 5);
        assert_eq!(third["sessions"][4]["sessionId"], "session-104");
        assert!(third.get("nextCursor").is_none());
        assert!(
            catalog_page(Vec::new(), None, &scope).unwrap()["sessions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn catalog_cursors_reject_malformed_tokens_and_changed_scopes() {
        let scope = catalog_scope(Some(Path::new("/sessions")), Some(Path::new("/one")));
        let page = catalog_page(catalog_fixture(51), None, &scope).unwrap();
        let params = json!({ "cursor": page["nextCursor"] });
        for other in [
            catalog_scope(Some(Path::new("/sessions")), Some(Path::new("/two"))),
            catalog_scope(Some(Path::new("/other-sessions")), Some(Path::new("/one"))),
            catalog_scope(Some(Path::new("/sessions")), None),
        ] {
            assert_eq!(
                decode_cursor(&params, &other).unwrap_err().code,
                INVALID_PARAMS
            );
        }
        for cursor in [
            json!(""),
            json!("not base64!"),
            json!(12),
            json!("x".repeat(MAX_CURSOR_BYTES + 1)),
        ] {
            assert_eq!(
                decode_cursor(&json!({ "cursor": cursor }), &scope)
                    .unwrap_err()
                    .code,
                INVALID_PARAMS
            );
        }
        assert!(
            decode_cursor(&json!({ "cursor": null }), &scope)
                .unwrap()
                .is_none()
        );
        let mut forged = decode_cursor(&params, &scope).unwrap().unwrap();
        forged.version = 2;
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&forged).unwrap());
        assert!(decode_cursor(&json!({ "cursor": raw }), &scope).is_err());
    }

    #[test]
    fn catalog_titles_are_bounded_and_unknown_activity_is_not_invented() {
        let row = CatalogRow {
            id: "session".into(),
            cwd: PathBuf::from("/workspace"),
            title: Some(format!("\u{1b}\n\u{202e}{}", "z".repeat(1000))),
            updated_ms: i64::MIN,
        }
        .to_value();
        assert_eq!(row["title"].as_str().unwrap(), "z".repeat(256));
        assert!(row.get("updatedAt").is_none());
        assert!(row.get("path").is_none());
    }

    #[test]
    fn list_discovers_saved_sessions_filters_workspaces_and_keeps_live_metadata() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        let handle = runtime.handle();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let other = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let other_cwd = other.path().canonicalize().unwrap();
            let mut saved = fixture(root.path(), &cwd);
            saved.append_session_info(Some("Saved title".into()));
            saved.save().await.unwrap();
            let original_path = saved.path.clone().unwrap();
            let original_bytes = std::fs::read(&original_path).unwrap();
            let mut unrelated = fixture(root.path(), &other_cwd);
            unrelated.save().await.unwrap();
            let options = test_options(root.path(), handle);
            let sessions = Arc::new(Mutex::new(HashMap::new()));
            let cx = AgentCx::for_testing();
            let all = list(&json!({}), &options, &sessions, &cx).await.unwrap();
            assert_eq!(all["sessions"].as_array().unwrap().len(), 2);
            let selected = list(&json!({ "cwd": cwd }), &options, &sessions, &cx)
                .await
                .unwrap();
            assert_eq!(selected["sessions"].as_array().unwrap().len(), 1);
            assert_eq!(selected["sessions"][0]["sessionId"], saved.header.id);
            assert_eq!(selected["sessions"][0]["title"], "Saved title");
            assert!(
                chrono::DateTime::parse_from_rfc3339(
                    selected["sessions"][0]["updatedAt"].as_str().unwrap()
                )
                .is_ok()
            );
            assert!(
                !selected
                    .to_string()
                    .contains(original_path.file_name().unwrap().to_str().unwrap())
            );

            saved.append_session_info(Some("Unsaved live title".into()));
            let (id, state) = build_acp_session(saved, true, cwd.clone(), &options, None).unwrap();
            sessions
                .lock(&cx)
                .await
                .unwrap()
                .insert(id.clone(), Arc::new(Mutex::new(state)));
            let selected = list(&json!({ "cwd": cwd }), &options, &sessions, &cx)
                .await
                .unwrap();
            assert_eq!(selected["sessions"].as_array().unwrap().len(), 1);
            assert_eq!(selected["sessions"][0]["sessionId"], id);
            assert_eq!(selected["sessions"][0]["title"], "Unsaved live title");
            assert_eq!(std::fs::read(original_path).unwrap(), original_bytes);
        });
    }

    #[test]
    fn listing_keeps_nonpersistent_busy_sessions_without_loading_global_history() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        let handle = runtime.handle();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut saved = fixture(root.path(), &cwd);
            saved.save().await.unwrap();
            let mut options = test_options(root.path(), handle);
            options.session_dir = None;
            let sessions = Arc::new(Mutex::new(HashMap::from([(
                "busy-session".to_string(),
                Arc::new(Mutex::new(super::super::AcpSessionState {
                    agent_session: None,
                    cwd: cwd.clone(),
                    config: Arc::new(crate::config::Config::default()),
                    plan_auto_approve: false,
                    plan_models: crate::acp::planning::ModelRoles::default(),
                    global_dir: root.path().to_path_buf(),
                    mcp: None,
                    available_models: Vec::new(),
                })),
            )])));
            let cx = AgentCx::for_testing();
            let result = list(
                &json!({ "cwd": null, "cursor": null }),
                &options,
                &sessions,
                &cx,
            )
            .await
            .unwrap();
            assert_eq!(result["sessions"].as_array().unwrap().len(), 1);
            assert_eq!(result["sessions"][0]["sessionId"], "busy-session");
            assert!(result["sessions"][0].get("updatedAt").is_none());
            options.session_dir = Some(root.path().join("not-created"));
            assert_eq!(
                list(&json!({}), &options, &sessions, &cx).await.unwrap(),
                result
            );
            assert!(!root.path().join("not-created").exists());
        });
    }

    #[test]
    fn catalog_reports_ambiguous_stores_instead_of_offering_the_wrong_session() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        let handle = runtime.handle();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut saved = fixture(root.path(), &cwd);
            saved.save().await.unwrap();
            let path = saved.path.as_ref().unwrap();
            std::fs::copy(path, path.with_file_name("same-id.jsonl")).unwrap();
            let options = test_options(root.path(), handle);
            let sessions = Arc::new(Mutex::new(HashMap::new()));
            let cx = AgentCx::for_testing();
            let error = list(&json!({}), &options, &sessions, &cx)
                .await
                .unwrap_err();
            assert_eq!(error.code, INVALID_PARAMS);
            assert!(error.message.contains("Ambiguous"));
        });
    }

    #[test]
    fn dispatcher_lists_loads_and_resumes_after_a_restart_in_protocol_order() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        let handle = runtime.handle();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut saved = fixture(root.path(), &cwd);
            saved.save().await.unwrap();
            let before = std::fs::read(saved.path.as_ref().unwrap()).unwrap();
            let options = test_options(root.path(), handle);
            let (in_tx, in_rx) = asupersync::channel::mpsc::channel::<String>(8);
            let (out_tx, out_rx) = std::sync::mpsc::sync_channel::<String>(32);
            let out_tx = AcpOutput::new(out_tx);
            for request in [
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": 1 } }),
                json!({ "jsonrpc": "2.0", "id": 2, "method": "session/list", "params": { "cwd": cwd } }),
                json!({ "jsonrpc": "2.0", "id": 3, "method": "session/load", "params": { "sessionId": saved.header.id, "cwd": cwd, "mcpServers": [] } }),
                json!({ "jsonrpc": "2.0", "id": 4, "method": "session/resume", "params": { "sessionId": saved.header.id, "cwd": cwd, "mcpServers": [] } }),
                json!({ "jsonrpc": "2.0", "method": "exit" }),
            ] {
                in_tx.try_send(request.to_string()).unwrap();
            }
            Box::pin(super::super::run(options, in_rx, out_tx)).await.unwrap();
            let messages = out_rx.try_iter().map(|line| serde_json::from_str::<Value>(&line).unwrap()).collect::<Vec<_>>();
            assert_eq!(messages.len(), 8);
            assert_eq!(messages[0]["result"]["agentCapabilities"]["loadSession"], true);
            assert_eq!(messages[1]["id"], 2);
            assert_eq!(messages[1]["result"]["sessions"][0]["sessionId"], saved.header.id);
            assert_eq!(messages[2]["params"]["update"]["sessionUpdate"], "user_message_chunk");
            assert_eq!(messages[3]["params"]["update"]["sessionUpdate"], "agent_message_chunk");
            assert_eq!(messages[4]["params"]["update"]["sessionUpdate"], "available_commands_update");
            assert_eq!(messages[5]["id"], 3);
            assert_eq!(messages[5]["result"]["configOptions"][1]["currentValue"], "off");
            assert_eq!(messages[6]["params"]["update"]["sessionUpdate"], "available_commands_update");
            assert_eq!(messages[7]["id"], 4);
            assert_eq!(messages[7]["result"]["resumed"], true);
            assert!(messages.iter().all(|message| message["method"] != "session/request_permission"));
            assert_eq!(std::fs::read(saved.path.as_ref().unwrap()).unwrap(), before);
        });
    }

    #[test]
    fn saved_session_reopens_original_store_without_mutating_it() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut original = fixture(root.path(), &cwd);
            original.save().await.unwrap();
            let path = original.path.clone().unwrap();
            let before = std::fs::read(&path).unwrap();
            let restored = open_saved_session(&original.header.id, &cwd, Some(root.path()))
                .await
                .unwrap();
            assert_eq!(restored.header.id, original.header.id);
            assert_eq!(
                restored.path.as_ref().unwrap().canonicalize().unwrap(),
                path.canonicalize().unwrap()
            );
            assert_eq!(restored.to_messages_for_current_path().len(), 2);
            assert_eq!(
                restored
                    .effective_thinking_level_for_current_path()
                    .as_deref(),
                Some("off")
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
        });
    }

    #[test]
    fn session_ids_cannot_open_arbitrary_paths_or_other_workspaces() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let other = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut session = fixture(root.path(), &cwd);
            session.save().await.unwrap();
            for id in [
                "../outside.jsonl",
                session.path.as_ref().unwrap().to_str().unwrap(),
            ] {
                assert_eq!(
                    open_saved_session(id, &cwd, Some(root.path()))
                        .await
                        .unwrap_err()
                        .code,
                    SESSION_NOT_FOUND
                );
            }
            assert_eq!(
                open_saved_session(
                    &session.header.id,
                    &other.path().canonicalize().unwrap(),
                    Some(root.path())
                )
                .await
                .unwrap_err()
                .code,
                SESSION_NOT_FOUND
            );
            assert_eq!(
                open_saved_session(&session.header.id, &cwd, None)
                    .await
                    .unwrap_err()
                    .code,
                SESSION_NOT_FOUND
            );
        });
    }

    #[test]
    fn load_validates_workspace_and_rejects_malformed_mcp_servers() {
        assert_eq!(requested_cwd(&json!({})).unwrap_err().code, INVALID_PARAMS);
        assert_eq!(
            requested_cwd(&json!({ "cwd": "relative" }))
                .unwrap_err()
                .code,
            INVALID_PARAMS
        );
        let cwd = std::env::current_dir().unwrap();
        let parse = |params: Value| crate::mcp::config::parse_acp_servers(&params, &cwd);
        assert!(
            parse(json!({ "mcpServers": [] }))
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert!(parse(json!({ "mcpServers": [{ "command": "must-not-run" }] })).is_err());
        assert!(parse(json!({ "mcpServers": null })).is_err());
        let servers = parse(json!({ "mcpServers": [{
            "name": "pending", "command": std::env::current_exe().unwrap(), "args": [], "env": [],
        }] }))
        .unwrap()
        .unwrap();
        assert_eq!(servers[0].provenance, crate::mcp::Provenance::Acp);
        assert!(requested_session_id(&json!({ "sessionId": " " })).is_err());
    }

    #[test]
    fn duplicate_ids_do_not_silently_choose_a_different_transcript() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut session = fixture(root.path(), &cwd);
            session.save().await.unwrap();
            let path = session.path.as_ref().unwrap();
            let original = std::fs::read(path).unwrap();
            let duplicate = path.with_file_name("divergent-copy.jsonl");
            std::fs::write(&duplicate, &original).unwrap();
            let error = open_saved_session(&session.header.id, &cwd, Some(root.path()))
                .await
                .unwrap_err();
            assert_eq!(error.code, INVALID_PARAMS);
            assert!(error.message.contains("Ambiguous"));
            assert_eq!(std::fs::read(path).unwrap(), original);
            assert_eq!(std::fs::read(duplicate).unwrap(), original);
        });
    }

    #[cfg(unix)]
    #[test]
    fn recovery_finds_sessions_saved_through_a_workspace_alias() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let aliases = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let alias = aliases.path().join("workspace");
            std::os::unix::fs::symlink(&cwd, &alias).unwrap();
            let mut saved = fixture(root.path(), &alias);
            saved.save().await.unwrap();
            let restored = open_saved_session(&saved.header.id, &cwd, Some(root.path()))
                .await
                .unwrap();
            assert_eq!(restored.header.id, saved.header.id);
            assert_eq!(restored.to_messages_for_current_path().len(), 2);
        });
    }

    #[test]
    fn replay_preserves_selected_branch_and_earlier_compacted_turns() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut session = fixture(root.path(), &cwd);
            let branch_point = session.leaf_id.clone().unwrap();
            session.append_model_message(user("abandoned sibling"));
            session.append_model_message(assistant("must not replay sibling"));
            assert!(session.navigate_to(&branch_point));
            let kept = session.append_model_message(user("selected branch"));
            let tip = session.append_model_message(assistant("selected answer"));
            session.save().await.unwrap();
            let path = session.path.clone().unwrap();
            let mut raw = std::fs::read_to_string(&path).unwrap();
            raw.push_str(
                &json!({
                    "type": "compaction", "id": "compaction-fixture", "parentId": tip,
                    "timestamp": "2026-01-01T00:00:00Z", "summary": "provider context summary",
                    "firstKeptEntryId": kept, "tokensBefore": 1000,
                })
                .to_string(),
            );
            raw.push('\n');
            std::fs::write(&path, &raw).unwrap();
            let restored = Session::open(path.to_str().unwrap()).await.unwrap();
            let (tx, rx) = std::sync::mpsc::sync_channel(32);
            let tx = AcpOutput::new(tx);
            replay_session(&restored, &restored.header.id, &tx)
                .await
                .unwrap();
            let lines = rx.try_iter().collect::<Vec<_>>();
            assert_eq!(lines.len(), 5);
            let text = lines.join("\n");
            assert!(text.contains("Remember this conversation"));
            assert!(text.contains("Preserved answer"));
            assert!(text.contains("selected branch"));
            assert!(text.contains("provider context summary"));
            assert!(!text.contains("abandoned sibling"));
            assert!(!text.contains("must not replay sibling"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        });
    }

    #[test]
    fn replay_renders_tool_calls_and_results_without_executing_them() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(async {
            let (tx, rx) = std::sync::mpsc::sync_channel(16);
            let tx = AcpOutput::new(tx);
            let call: Message = serde_json::from_value(json!({
                "role": "assistant", "api": "test", "provider": "test", "model": "test",
                "usage": Usage::default(), "stopReason": "toolUse", "timestamp": 1,
                "content": [
                    { "type": "text", "text": "historic call", "textSignature": "private-signature" },
                    { "type": "toolCall", "id": "call-1", "name": "bash", "arguments": { "command": "do-not-execute" } },
                    { "type": "redacted_thinking", "data": "private-redacted-state" }
                ],
            })).unwrap();
            let result: Message = serde_json::from_value(json!({
                "role": "toolResult", "toolCallId": "call-1", "toolName": "bash",
                "content": [{ "type": "image", "data": "cG5n", "mimeType": "image/png" }],
                "details": { "private": "not-for-display" }, "isError": true, "timestamp": 2,
            })).unwrap();
            replay_message(&call, "session", &tx).await.unwrap();
            replay_message(&result, "session", &tx).await.unwrap();
            let lines = rx.try_iter().collect::<Vec<_>>();
            let updates = lines.iter().map(|line| serde_json::from_str::<Value>(line).unwrap()["params"]["update"].clone()).collect::<Vec<_>>();
            assert_eq!(updates.len(), 3);
            assert_eq!(updates[0]["sessionUpdate"], "agent_message_chunk");
            assert_eq!(updates[1]["sessionUpdate"], "tool_call");
            assert_eq!(updates[2]["toolCallId"], "call-1");
            assert_eq!(updates[2]["status"], "failed");
            assert_eq!(updates[2]["content"][0]["content"]["type"], "image");
            let serialized = lines.join("\n");
            for private in ["private-signature", "private-redacted-state", "not-for-display"] {
                assert!(!serialized.contains(private));
            }
        });
    }

    #[test]
    fn saved_interim_replies_replay_in_order_without_reexecuting_writes() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let mut session = Session::create_with_dir_and_store(
                Some(root.path().to_path_buf()),
                SessionStoreKind::Jsonl,
            );
            session.header.cwd = root.path().display().to_string();
            let progress = "## Progress\n\nFixing café 🦀 now.";
            session.append_model_message(user("Fix the problem"));
            session.append_model_message(
                serde_json::from_value(json!({
                    "role": "assistant", "api": "test", "provider": "test", "model": "test",
                    "usage": Usage::default(), "stopReason": "toolUse", "timestamp": 1,
                    "content": [{
                        "type": "toolCall", "id": "reply", "name": "write",
                        "arguments": { "path": "out://progress", "content": progress },
                    }],
                }))
                .unwrap(),
            );
            for (id, tool, failed, details) in [
                (
                    "reply",
                    "write",
                    false,
                    json!({
                        "schema": "pi.interim_response.v1", "text": progress,
                        "private": "private-reply-metadata",
                    }),
                ),
                (
                    "failed",
                    "write",
                    true,
                    json!({
                        "schema": "pi.interim_response.v1", "text": "failed-reply-must-not-display",
                    }),
                ),
                (
                    "ordinary",
                    "read",
                    false,
                    json!({
                        "schema": "pi.interim_response.v1", "text": "other-tool-must-not-display",
                    }),
                ),
                (
                    "malformed",
                    "write",
                    false,
                    json!({
                        "schema": "unknown", "text": "malformed-reply-must-not-display",
                    }),
                ),
            ] {
                session.append_model_message(Message::ToolResult(Arc::new(
                    crate::model::ToolResultMessage {
                        tool_call_id: id.into(),
                        tool_name: tool.into(),
                        content: vec![ContentBlock::Text(TextContent::new("Tool acknowledgment"))],
                        details: Some(details),
                        is_error: failed,
                        timestamp: 2,
                    },
                )));
            }
            session.append_model_message(assistant("Finished the fix"));
            session.save().await.unwrap();
            let path = session.path.clone().unwrap();
            let before = std::fs::read(&path).unwrap();
            let restored = Session::open(path.to_str().unwrap()).await.unwrap();
            let (tx, rx) = std::sync::mpsc::sync_channel(16);
            replay_session(&restored, &restored.header.id, &AcpOutput::new(tx))
                .await
                .unwrap();
            let lines = rx.try_iter().collect::<Vec<_>>();
            let updates = lines
                .iter()
                .map(|line| {
                    serde_json::from_str::<Value>(line).unwrap()["params"]["update"].clone()
                })
                .collect::<Vec<_>>();
            assert_eq!(updates.len(), 8);
            assert_eq!(updates[0]["sessionUpdate"], "user_message_chunk");
            assert_eq!(updates[1]["sessionUpdate"], "tool_call");
            assert_eq!(updates[2]["toolCallId"], "reply");
            assert_eq!(updates[2]["status"], "completed");
            assert_eq!(updates[3]["sessionUpdate"], "agent_message_chunk");
            assert_eq!(
                updates[3]["content"],
                json!({ "type": "text", "text": progress })
            );
            assert_eq!(updates[4]["status"], "failed");
            assert_eq!(updates[7]["content"]["text"], "Finished the fix");
            let serialized = lines.join("\n");
            for hidden in [
                "private-reply-metadata",
                "failed-reply-must-not-display",
                "other-tool-must-not-display",
                "malformed-reply-must-not-display",
            ] {
                assert!(!serialized.contains(hidden));
            }
            assert_eq!(std::fs::read(&path).unwrap(), before);
        });
    }

    #[test]
    fn replay_hides_non_display_custom_messages() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(async {
            let (tx, rx) = std::sync::mpsc::sync_channel(4);
            let tx = AcpOutput::new(tx);
            for display in [false, true] {
                let message = Message::Custom(crate::model::CustomMessage {
                    custom_type: "extension-state".into(),
                    content: if display { "visible" } else { "private" }.into(),
                    display,
                    details: None,
                    timestamp: 1,
                });
                replay_message(&message, "session", &tx).await.unwrap();
            }
            let lines = rx.try_iter().collect::<Vec<_>>();
            assert_eq!(lines.len(), 1);
            assert!(lines[0].contains("visible"));
            assert!(!lines[0].contains("private"));
        });
    }

    #[test]
    fn custom_messages_round_trip_through_saved_history_without_private_metadata() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let mut session = Session::create_with_dir(Some(root.path().to_path_buf()));
            session.header.cwd = root.path().display().to_string();
            let visible = "Visible extension output: café 🦀\nsecond line";
            for (display, text) in [(false, "hidden-extension-state"), (true, visible)] {
                session.append_model_message(Message::Custom(crate::model::CustomMessage {
                    content: text.to_string(),
                    custom_type: "extension-status".to_string(),
                    display,
                    details: Some(json!({ "private": "private-custom-details" })),
                    timestamp: 1,
                }));
            }
            session.save().await.unwrap();
            let path = session.path.as_ref().unwrap();
            let before = std::fs::read(path).unwrap();
            let restored = Session::open(path.to_str().unwrap()).await.unwrap();
            let (tx, rx) = std::sync::mpsc::sync_channel(4);
            let tx = AcpOutput::new(tx);
            replay_session(&restored, &restored.header.id, &tx)
                .await
                .unwrap();
            let lines = rx.try_iter().collect::<Vec<_>>();
            assert_eq!(lines.len(), 1);
            let notification: Value = serde_json::from_str(&lines[0]).unwrap();
            assert_eq!(notification["method"], "session/update");
            assert_eq!(notification["params"]["sessionId"], restored.header.id);
            assert_eq!(
                notification["params"]["update"]["sessionUpdate"],
                "agent_message_chunk"
            );
            assert_eq!(
                notification["params"]["update"]["content"],
                json!({
                    "type": "text", "text": visible,
                })
            );
            assert!(!lines[0].contains("hidden-extension-state"));
            assert!(!lines[0].contains("private-custom-details"));
            assert_eq!(std::fs::read(path).unwrap(), before);
        });
    }

    #[test]
    fn history_delivery_yields_on_backpressure_and_fails_on_disconnect() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        runtime.block_on(async {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let tx = AcpOutput::new(tx);
            tx.try_send("earlier".to_string()).unwrap();
            let reader = async {
                sleep(wall_now(), Duration::from_millis(10)).await;
                assert_eq!(rx.try_recv().unwrap(), "earlier");
            };
            let (result, ()) = futures::join!(send_line(&tx, "later".to_string()), reader);
            result.unwrap();
            assert_eq!(rx.try_recv().unwrap(), "later");
            drop(rx);
            assert!(send_line(&tx, "not-delivered".into()).await.is_err());
        });
    }

    #[test]
    fn load_rehydrates_and_replays_but_resume_reuses_state_without_replay() {
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        let runtime_handle = runtime.handle();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let cwd = project.path().canonicalize().unwrap();
            let mut saved = fixture(root.path(), &cwd);
            saved.save().await.unwrap();
            let path = saved.path.clone().unwrap();
            let before = std::fs::read(&path).unwrap();
            let mut auth = AuthStorage::load(root.path().join("auth.json")).unwrap();
            auth.set(
                "anthropic",
                AuthCredential::ApiKey {
                    key: "not-a-live-key".into(),
                },
            );
            let registry = crate::models::ModelRegistry::load(&auth, None);
            let entry = registry.find("anthropic", "claude-sonnet-4-5").unwrap();
            let options = AcpOptions {
                settings_source: None,
                workspace_trust_guard: None,
                launch: crate::acp::AcpLaunchOptions::default(),
                config: crate::config::Config::default(),
                available_models: vec![entry],
                model_registry: registry,
                auth,
                runtime_handle,
                oauth_refresh_failures: Vec::new(),
                session_dir: Some(root.path().into()),
                skills_prompt: None,
            };
            let sessions = Arc::new(Mutex::new(HashMap::new()));
            let cx = AgentCx::for_testing();
            let (tx, rx) = std::sync::mpsc::sync_channel(32);
            let tx = AcpOutput::new(tx);
            let client = AcpPermissionClient {
                out_tx: tx.clone(),
                pending: Arc::clone(&tx.shared.pending_permissions),
                request_counter: Arc::new(AtomicU64::new(0)),
                timeout: Duration::from_secs(1),
                cx: cx.clone(),
            };
            let params = json!({ "sessionId": saved.header.id, "cwd": cwd, "mcpServers": [] });
            let result = load(&params, &options, &client, &sessions, &cx, &tx, true)
                .await
                .unwrap();
            assert_eq!(
                result["configOptions"][0]["currentValue"],
                "anthropic/claude-sonnet-4-5"
            );
            assert_eq!(result["configOptions"][1]["currentValue"], "off");
            // The dispatcher sends its response only after load returns.
            send_line(&tx, super::super::json_rpc_ok(json!(7), result))
                .await
                .unwrap();
            let lines = rx
                .try_iter()
                .map(|line| serde_json::from_str::<Value>(&line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(lines.len(), 4);
            assert_eq!(
                lines[0]["params"]["update"]["sessionUpdate"],
                "user_message_chunk"
            );
            assert_eq!(
                lines[1]["params"]["update"]["sessionUpdate"],
                "agent_message_chunk"
            );
            assert_eq!(
                lines[2]["params"]["update"]["sessionUpdate"],
                "available_commands_update"
            );
            assert_eq!(lines[3]["id"], 7);
            let first = sessions
                .lock(&cx)
                .await
                .unwrap()
                .get(&saved.header.id)
                .unwrap()
                .clone();
            load(&params, &options, &client, &sessions, &cx, &tx, false)
                .await
                .unwrap();
            let resume_updates = rx
                .try_iter()
                .map(|line| serde_json::from_str::<Value>(&line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(resume_updates.len(), 1);
            assert_eq!(
                resume_updates[0]["params"]["update"]["sessionUpdate"],
                "available_commands_update"
            );
            let second = sessions
                .lock(&cx)
                .await
                .unwrap()
                .get(&saved.header.id)
                .unwrap()
                .clone();
            assert!(Arc::ptr_eq(&first, &second));
            let mut state = first.lock(&cx).await.unwrap();
            let retained = state.agent_session.take().unwrap();
            drop(state);
            assert_eq!(
                load(&params, &options, &client, &sessions, &cx, &tx, true)
                    .await
                    .unwrap_err()
                    .code,
                PROMPT_IN_PROGRESS
            );
            first.lock(&cx).await.unwrap().agent_session = Some(retained);
            assert_eq!(std::fs::read(&path).unwrap(), before);
        });
    }
}
