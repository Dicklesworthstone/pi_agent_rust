use super::conversation::extension_model_from_entry;
use super::*;

#[derive(Clone)]
pub(super) struct InteractiveExtensionHostActions {
    pub(super) session: Arc<Mutex<Session>>,
    pub(super) agent: Arc<Mutex<InteractiveAgent>>,
    pub(super) event_tx: mpsc::Sender<PiMsg>,
    pub(super) extension_streaming: Arc<AtomicBool>,
    pub(super) user_queue: Arc<StdMutex<InteractiveMessageQueue>>,
    pub(super) injected_queue: Arc<StdMutex<InjectedMessageQueue>>,
    pub(super) session_action_admission: SessionActionAdmissionGate,
}

impl InteractiveExtensionHostActions {
    const fn should_trigger_turn(
        deliver_as: Option<ExtensionDeliverAs>,
        trigger_turn: bool,
    ) -> bool {
        trigger_turn && !matches!(deliver_as, Some(ExtensionDeliverAs::NextTurn))
    }

    async fn acquire_session_action_admission(
        &self,
        origin: Option<crate::extensions::SessionActionOrigin>,
    ) -> crate::error::Result<OwnedMutexGuard<()>> {
        acquire_session_action_admission(&self.session_action_admission, origin).await
    }

    #[allow(clippy::unnecessary_wraps)]
    fn queue_custom_message(
        &self,
        deliver_as: Option<ExtensionDeliverAs>,
        message: ModelMessage,
    ) -> crate::error::Result<()> {
        let deliver_as = deliver_as.unwrap_or(ExtensionDeliverAs::Steer);
        let kind = match deliver_as {
            ExtensionDeliverAs::FollowUp => QueuedMessageKind::FollowUp,
            ExtensionDeliverAs::Steer | ExtensionDeliverAs::NextTurn => QueuedMessageKind::Steering,
        };
        let Ok(mut queue) = self.injected_queue.lock() else {
            return Ok(());
        };
        match kind {
            QueuedMessageKind::Steering => queue.push_steering(message),
            QueuedMessageKind::FollowUp => queue.push_follow_up(message),
        }
        Ok(())
    }

    fn append_idle_message(&self, message: ModelMessage) -> crate::error::Result<String> {
        // The caller holds Session-action authority. Recovery acquires that
        // authority while owning Agent, so never wait for Agent here. Holding
        // both successful try-locks keeps the transcript and live Agent on
        // the same Session without introducing the opposite lock order.
        let Ok(mut agent_guard) = self.agent.try_lock() else {
            return Err(crate::error::Error::session(
                "agent busy while delivering an extension message",
            ));
        };
        let Ok(mut session_guard) = self.session.try_lock() else {
            return Err(crate::error::Error::session(
                "session busy while delivering an extension message".to_string(),
            ));
        };
        let session_id = session_guard.header.id.clone();
        session_guard.append_model_message(message.clone());
        agent_guard.add_message(message);
        Ok(session_id)
    }

    fn current_session_id(&self) -> crate::error::Result<String> {
        let Ok(session) = self.session.try_lock() else {
            return Err(crate::error::Error::session(
                "session busy while queuing extension input".to_string(),
            ));
        };
        Ok(session.header.id.clone())
    }
}

#[async_trait]
impl ExtensionHostActions for InteractiveExtensionHostActions {
    async fn send_message(
        &self,
        message: ExtensionSendMessage,
        origin: Option<crate::extensions::SessionActionOrigin>,
    ) -> crate::error::Result<()> {
        let _session_action_permit = self.acquire_session_action_admission(origin).await?;
        let custom_message = ModelMessage::Custom(CustomMessage {
            content: message.content,
            custom_type: message.custom_type,
            display: message.display,
            details: message.details,
            timestamp: Utc::now().timestamp_millis(),
        });
        let cx = Cx::current().unwrap_or_else(Cx::for_request);

        let is_streaming = self.extension_streaming.load(Ordering::SeqCst);
        if is_streaming {
            // Queue into the agent loop; session persistence happens when the message is delivered.
            self.queue_custom_message(message.deliver_as, custom_message.clone())?;
            if let ModelMessage::Custom(custom) = &custom_message
                && custom.display
            {
                let owner_session_id = self.current_session_id()?;
                let _ = enqueue_pi_event(
                    &self.event_tx,
                    &cx,
                    PiMsg::SessionSystemNote {
                        owner_session_id,
                        message: custom.content.clone(),
                    },
                )
                .await;
            }
            return Ok(());
        }

        // Agent is idle: persist immediately and update in-memory history so it affects the next run.
        let session_id = self.append_idle_message(custom_message.clone())?;

        if let ModelMessage::Custom(custom) = &custom_message
            && custom.display
        {
            let _ = enqueue_pi_event(
                &self.event_tx,
                &cx,
                PiMsg::SessionSystemNote {
                    owner_session_id: session_id.clone(),
                    message: custom.content.clone(),
                },
            )
            .await;
        }

        if Self::should_trigger_turn(message.deliver_as, message.trigger_turn) {
            let _ = enqueue_pi_event(
                &self.event_tx,
                &cx,
                PiMsg::EnqueuePendingInput {
                    session_id,
                    input: PendingInput::Continue,
                },
            )
            .await;
        }

        Ok(())
    }

    async fn send_user_message(
        &self,
        message: ExtensionSendUserMessage,
        origin: Option<crate::extensions::SessionActionOrigin>,
    ) -> crate::error::Result<()> {
        let _session_action_permit = self.acquire_session_action_admission(origin).await?;
        let is_streaming = self.extension_streaming.load(Ordering::SeqCst);
        if is_streaming {
            let deliver_as = message.deliver_as.unwrap_or(ExtensionDeliverAs::Steer);
            let Ok(mut queue) = self.user_queue.lock() else {
                return Ok(());
            };
            let queued = QueuedAgentMessage::generated(build_user_message(message.text));
            match deliver_as {
                ExtensionDeliverAs::FollowUp => queue.push_follow_up(queued),
                ExtensionDeliverAs::Steer | ExtensionDeliverAs::NextTurn => {
                    queue.push_steering(queued);
                }
            }
            return Ok(());
        }

        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let session_id = self.current_session_id()?;
        let _ = enqueue_pi_event(
            &self.event_tx,
            &cx,
            PiMsg::EnqueuePendingInput {
                session_id,
                input: PendingInput::GeneratedText(message.text),
            },
        )
        .await;
        Ok(())
    }
}

pub(super) struct InteractiveExtensionSession {
    pub(super) session: Arc<Mutex<Session>>,
    pub(super) model_entry: Arc<StdMutex<ModelEntry>>,
    pub(super) model_catalog: crate::agent::ExtensionModelCatalog,
    pub(super) is_streaming: Arc<AtomicBool>,
    pub(super) is_compacting: Arc<AtomicBool>,
    pub(super) config: Config,
    pub(super) save_enabled: bool,
    pub(super) provider_admission: crate::agent::ProviderAdmissionGate,
    pub(super) session_action_admission: SessionActionAdmissionGate,
}

async fn acquire_session_action_admission(
    gate: &SessionActionAdmissionGate,
    origin: Option<crate::extensions::SessionActionOrigin>,
) -> crate::error::Result<OwnedMutexGuard<()>> {
    let origin = origin.ok_or_else(|| {
        crate::error::Error::session("extension Session action is missing trusted task provenance")
    })?;
    let cx = crate::agent_cx::AgentCx::for_current_or_request();
    let permit = gate.acquire(cx.cx()).await?;
    if !gate.origin_source().accepts(&origin) {
        return Err(crate::error::Error::session(
            "active Session changed before the extension action could be applied",
        ));
    }
    Ok(permit)
}

fn current_path_model_pair(session: &Session) -> Option<(String, String)> {
    session.effective_model_for_current_path()
}

fn current_path_model_fields(session: &Session) -> (Option<String>, Option<String>) {
    if let Some((provider, model_id)) = current_path_model_pair(session) {
        (Some(provider), Some(model_id))
    } else {
        (None, None)
    }
}

fn current_path_thinking_level(session: &Session) -> Option<String> {
    session.effective_thinking_level_for_current_path()
}

fn session_model_entry(
    shared_model: &ModelEntry,
    catalog: Option<&crate::agent::ExtensionModelCatalogSnapshot>,
    session: &Session,
) -> Option<ModelEntry> {
    let (provider, model_id) = current_path_model_pair(session)?;
    catalog
        .and_then(|catalog| catalog.find(&provider, &model_id))
        .or_else(|| {
            (shared_model
                .model
                .provider
                .trim()
                .eq_ignore_ascii_case(provider.trim())
                && shared_model
                    .model
                    .id
                    .trim()
                    .eq_ignore_ascii_case(model_id.trim()))
            .then(|| shared_model.clone())
        })
}

fn session_model_state_value(
    shared_model: &ModelEntry,
    catalog: Option<&crate::agent::ExtensionModelCatalogSnapshot>,
    session: &Session,
) -> Value {
    if let Some(entry) = session_model_entry(shared_model, catalog, session) {
        return extension_model_from_entry(&entry);
    }
    match current_path_model_pair(session) {
        Some((provider, model_id)) => json!({
            "provider": provider,
            "id": model_id,
        }),
        None => Value::Null,
    }
}

impl InteractiveExtensionSession {
    async fn acquire_session_action_admission(
        &self,
        origin: Option<crate::extensions::SessionActionOrigin>,
    ) -> crate::error::Result<OwnedMutexGuard<()>> {
        acquire_session_action_admission(&self.session_action_admission, origin).await
    }

    async fn persist_mutations(&self, session: &mut Session) -> crate::error::Result<()> {
        if self.save_enabled {
            crate::agent::persist_session_mutations(
                session,
                &self.provider_admission,
                crate::session::AutosaveFlushTrigger::Manual,
            )
            .await?;
        }
        Ok(())
    }
}

// Note on `OwnedMutexGuard` below: `asupersync::sync::MutexGuard` is `!Send` as
// of asupersync 0.3.9, while `#[async_trait]` boxes every method here as
// `dyn Future + Send`. The mutating methods hold the session lock across
// `persist_mutations().await` — so the mutation and its guarded save stay
// one critical section — so they must take an *owned* guard, which is `Send`.
// Read-only methods that never await under the lock keep the cheaper borrow.
#[async_trait]
impl ExtensionSession for InteractiveExtensionSession {
    async fn get_state(&self) -> Value {
        let shared_model = self
            .model_entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let fallback_model = extension_model_from_entry(&shared_model);
        let catalog = self.model_catalog.snapshot().ok();

        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let (
            model,
            session_file,
            session_id,
            session_name,
            message_count,
            thinking_level,
            durability_mode,
            autosave_pending_mutations,
            autosave_max_pending_mutations,
            autosave_flush_failed_count,
            autosave_backpressure,
            persistence_status,
        ) = self.session.lock(&cx).await.map_or_else(
            |_| {
                (
                    fallback_model.clone(),
                    None,
                    String::new(),
                    None,
                    0,
                    "off".to_string(),
                    "balanced".to_string(),
                    0usize,
                    0usize,
                    0u64,
                    false,
                    "unknown".to_string(),
                )
            },
            |guard| {
                let model = session_model_state_value(&shared_model, catalog.as_ref(), &guard);
                let message_count = guard
                    .entries_for_current_path()
                    .iter()
                    .filter(|entry| matches!(entry, SessionEntry::Message(_)))
                    .count();
                let session_name = guard.get_name();
                let thinking_level =
                    current_path_thinking_level(&guard).unwrap_or_else(|| "off".to_string());
                let autosave_metrics = guard.autosave_metrics();
                let durability_mode = guard.autosave_durability_mode().as_str().to_string();
                let autosave_backpressure = autosave_metrics.max_pending_mutations > 0
                    && autosave_metrics.pending_mutations >= autosave_metrics.max_pending_mutations;
                let persistence_status = if autosave_metrics.flush_failed > 0 {
                    "degraded"
                } else if autosave_backpressure {
                    "backpressure"
                } else if autosave_metrics.pending_mutations > 0 {
                    "draining"
                } else {
                    "healthy"
                }
                .to_string();
                (
                    model,
                    guard.session_file().map(|p| p.display().to_string()),
                    guard.header.id.clone(),
                    session_name,
                    message_count,
                    thinking_level,
                    durability_mode,
                    autosave_metrics.pending_mutations,
                    autosave_metrics.max_pending_mutations,
                    autosave_metrics.flush_failed,
                    autosave_backpressure,
                    persistence_status,
                )
            },
        );

        json!({
            "model": model,
            "thinkingLevel": thinking_level,
            "isStreaming": self.is_streaming.load(Ordering::SeqCst),
            "isCompacting": self.is_compacting.load(Ordering::SeqCst),
            "steeringMode": self.config.steering_queue_mode().as_str(),
            "followUpMode": self.config.follow_up_queue_mode().as_str(),
            "sessionFile": session_file,
            "sessionId": session_id,
            "sessionName": session_name,
            "autoCompactionEnabled": self.config.compaction_enabled(),
            "messageCount": message_count,
            "pendingMessageCount": autosave_pending_mutations,
            "durabilityMode": durability_mode,
            "autosavePendingMutations": autosave_pending_mutations,
            "autosaveMaxPendingMutations": autosave_max_pending_mutations,
            "autosaveFlushFailedCount": autosave_flush_failed_count,
            "autosaveBackpressure": autosave_backpressure,
            "persistenceStatus": persistence_status,
        })
    }

    async fn get_messages(&self) -> Vec<SessionMessage> {
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let Ok(guard) = self.session.lock(&cx).await else {
            return Vec::new();
        };
        guard
            .entries_for_current_path()
            .iter()
            .filter_map(|entry| match entry {
                SessionEntry::Message(msg) => match msg.message {
                    SessionMessage::User { .. }
                    | SessionMessage::Assistant { .. }
                    | SessionMessage::ToolResult { .. }
                    | SessionMessage::BashExecution { .. }
                    | SessionMessage::Custom { .. } => Some(msg.message.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>()
    }

    async fn get_entries(&self) -> Vec<Value> {
        // Spec §3.1: return ALL session entries (entire session file), append order.
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let Ok(guard) = self.session.lock(&cx).await else {
            return Vec::new();
        };
        guard
            .entries
            .iter()
            .filter_map(|entry| serde_json::to_value(entry).ok())
            .collect()
    }

    async fn get_branch(&self) -> Vec<Value> {
        // Spec §3.2: return current path from root to leaf.
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let Ok(guard) = self.session.lock(&cx).await else {
            return Vec::new();
        };
        guard
            .entries_for_current_path()
            .iter()
            .filter_map(|entry| serde_json::to_value(*entry).ok())
            .collect()
    }

    async fn set_name(
        &self,
        name: String,
        origin: Option<crate::extensions::SessionActionOrigin>,
    ) -> crate::error::Result<()> {
        let _session_action_permit = self.acquire_session_action_admission(origin).await?;
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let mut guard = OwnedMutexGuard::lock(Arc::clone(&self.session), &cx)
            .await
            .map_err(|err| crate::error::Error::session(format!("session lock failed: {err}")))?;
        guard.set_name(&name);
        self.persist_mutations(&mut guard).await?;
        Ok(())
    }

    async fn append_message(
        &self,
        message: SessionMessage,
        origin: Option<crate::extensions::SessionActionOrigin>,
    ) -> crate::error::Result<()> {
        let _session_action_permit = self.acquire_session_action_admission(origin).await?;
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let mut guard = OwnedMutexGuard::lock(Arc::clone(&self.session), &cx)
            .await
            .map_err(|err| crate::error::Error::session(format!("session lock failed: {err}")))?;
        guard.append_message(message);
        self.persist_mutations(&mut guard).await?;
        Ok(())
    }

    async fn append_custom_entry(
        &self,
        custom_type: String,
        data: Option<Value>,
        origin: Option<crate::extensions::SessionActionOrigin>,
    ) -> crate::error::Result<()> {
        let _session_action_permit = self.acquire_session_action_admission(origin).await?;
        if custom_type.trim().is_empty() {
            return Err(crate::error::Error::validation(
                "customType must not be empty",
            ));
        }
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let mut guard = OwnedMutexGuard::lock(Arc::clone(&self.session), &cx)
            .await
            .map_err(|err| crate::error::Error::session(format!("session lock failed: {err}")))?;
        guard.append_custom_entry(custom_type, data);
        self.persist_mutations(&mut guard).await?;
        Ok(())
    }

    async fn set_model(
        &self,
        provider: String,
        model_id: String,
        origin: Option<crate::extensions::SessionActionOrigin>,
    ) -> crate::error::Result<()> {
        let _session_action_permit = self.acquire_session_action_admission(origin).await?;
        let catalog = self.model_catalog.snapshot()?;
        let (provider, model_id) = catalog.resolve_selection(&provider, &model_id)?;
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let mut guard = OwnedMutexGuard::lock(Arc::clone(&self.session), &cx)
            .await
            .map_err(|err| crate::error::Error::session(format!("session lock failed: {err}")))?;
        catalog.select_resolved(&mut guard, provider, model_id);
        self.persist_mutations(&mut guard).await?;
        Ok(())
    }

    async fn get_model(&self) -> (Option<String>, Option<String>) {
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let Ok(guard) = self.session.lock(&cx).await else {
            return (None, None);
        };
        current_path_model_fields(&guard)
    }

    async fn set_thinking_level(
        &self,
        level: String,
        origin: Option<crate::extensions::SessionActionOrigin>,
    ) -> crate::error::Result<()> {
        let _session_action_permit = self.acquire_session_action_admission(origin).await?;
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let shared_model = self.model_entry.lock().map(|entry| entry.clone()).ok();
        let catalog = self.model_catalog.snapshot().ok();
        let mut guard = OwnedMutexGuard::lock(Arc::clone(&self.session), &cx)
            .await
            .map_err(|err| crate::error::Error::session(format!("session lock failed: {err}")))?;
        let effective_level = level.parse::<crate::model::ThinkingLevel>().map_or_else(
            |_| level.clone(),
            |parsed| {
                let target = shared_model.as_ref().and_then(|shared| {
                    if current_path_model_pair(&guard).is_none() {
                        Some(shared.clone())
                    } else {
                        session_model_entry(shared, catalog.as_ref(), &guard)
                    }
                });
                target.map_or_else(
                    || level.clone(),
                    |entry| entry.clamp_thinking_level(parsed).to_string(),
                )
            },
        );
        let changed =
            current_path_thinking_level(&guard).as_deref() != Some(effective_level.as_str());
        guard.set_model_header(None, None, Some(effective_level.clone()));
        if changed {
            guard.append_thinking_level_change(effective_level);
        }
        if changed {
            self.persist_mutations(&mut guard).await?;
        }
        Ok(())
    }

    async fn get_thinking_level(&self) -> Option<String> {
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let Ok(guard) = self.session.lock(&cx).await else {
            return None;
        };
        current_path_thinking_level(&guard)
    }

    async fn set_label(
        &self,
        target_id: String,
        label: Option<String>,
        origin: Option<crate::extensions::SessionActionOrigin>,
    ) -> crate::error::Result<()> {
        let _session_action_permit = self.acquire_session_action_admission(origin).await?;
        let cx = Cx::current().unwrap_or_else(Cx::for_request);
        let mut guard = OwnedMutexGuard::lock(Arc::clone(&self.session), &cx)
            .await
            .map_err(|err| crate::error::Error::session(format!("session lock failed: {err}")))?;
        if guard.add_label(&target_id, label).is_none() {
            return Err(crate::error::Error::validation(format!(
                "target entry '{target_id}' not found in session"
            )));
        }
        self.persist_mutations(&mut guard).await?;
        Ok(())
    }
}

pub fn format_extension_ui_prompt(request: &ExtensionUiRequest) -> String {
    render_extension_ui_prompt(request, None).0
}

pub(crate) fn render_extension_ui_prompt(
    request: &ExtensionUiRequest,
    selected: Option<usize>,
) -> (String, Option<usize>) {
    let title = request
        .payload
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Extension");
    let message = request
        .payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("");

    // Capability provenance is host-authenticated metadata. Generic requests
    // retain the explicit/payload fallback used by the extension UI protocol.
    let capability_identity = request.capability_prompt_identity();
    let provenance = capability_identity
        .map(|(extension_id, _)| extension_id)
        .or(request.extension_id.as_deref())
        .or_else(|| request.payload.get("extension_id").and_then(Value::as_str))
        .unwrap_or("unknown");

    // This prompt is written directly to a terminal in the line-oriented
    // surface. Sanitize every extension-controlled display string before
    // formatting so OSC/DCS/CSI sequences cannot escape the prompt.
    let title = super::tool_render::sanitize_terminal_line(title);
    let message = super::tool_render::sanitize_terminal_text(message);
    let provenance = super::tool_render::sanitize_terminal_line(provenance);
    let capability = capability_identity
        .map(|(_, capability)| super::tool_render::sanitize_terminal_line(capability));

    let mut focused_line = None;
    let mut text = match request.method.as_str() {
        "confirm" => {
            let mut out = capability.as_deref().map_or_else(
                || format!("[{provenance}] confirm: {title}\n{message}\n\nEnter yes/no, or 'cancel'."),
                |capability| {
                    format!(
                        "[{provenance}] capability request: {capability}\n{message}\n\nEnter yes/no, or 'cancel'."
                    )
                },
            );
            if let Some(selected) = selected {
                for (index, label) in ["Yes", "No"].iter().enumerate() {
                    out.push('\n');
                    let cursor = if index == selected {
                        focused_line = Some(out.lines().count());
                        '>'
                    } else {
                        ' '
                    };
                    let _ = write!(out, "{cursor} {}) {label}", index + 1);
                }
            }
            out
        }
        "select" => {
            let options = request
                .payload
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let mut out = String::new();
            let _ = writeln!(&mut out, "[{provenance}] select: {title}");
            if !message.trim().is_empty() {
                let _ = writeln!(&mut out, "{message}");
            }
            for (idx, opt) in options.iter().enumerate() {
                let label = opt
                    .get("label")
                    .and_then(Value::as_str)
                    .or_else(|| opt.get("value").and_then(Value::as_str))
                    .or_else(|| opt.as_str())
                    .unwrap_or("");
                let label = super::tool_render::sanitize_terminal_line(label);
                let cursor = if selected == Some(idx) {
                    focused_line = Some(out.lines().count());
                    '>'
                } else {
                    ' '
                };
                let _ = writeln!(&mut out, "{cursor} {}) {label}", idx + 1);
            }
            out.push_str("\nEnter a number, label, or 'cancel'.");
            out
        }
        "input" => format!("[{provenance}] input: {title}\n{message}"),
        "editor" => format!("[{provenance}] editor: {title}\n{message}"),
        _ => format!("[{provenance}] {title} {message}"),
    };
    if selected.is_some() && matches!(request.method.as_str(), "select" | "confirm") {
        text.push_str("\nUp/Down: move  Enter: confirm  Esc: cancel (or type an answer)");
    }
    (text, focused_line)
}

pub fn parse_extension_ui_response(
    request: &ExtensionUiRequest,
    input: &str,
) -> Result<ExtensionUiResponse, String> {
    let trimmed = input.trim();

    if trimmed.eq_ignore_ascii_case("cancel") || trimmed.eq_ignore_ascii_case("c") {
        return Ok(ExtensionUiResponse {
            id: request.id.clone(),
            value: None,
            cancelled: true,
        });
    }

    match request.method.as_str() {
        "confirm" => {
            let value = match trimmed.to_lowercase().as_str() {
                "y" | "yes" | "true" | "1" => true,
                // The keyboard picker labels No as option 2. Keep 0 as the
                // legacy numeric alias while accepting the displayed number.
                "n" | "no" | "false" | "0" | "2" => false,
                _ => {
                    return Err("Invalid confirmation. Enter yes/no, or 'cancel'.".to_string());
                }
            };
            Ok(ExtensionUiResponse {
                id: request.id.clone(),
                value: Some(if request.is_capability_prompt() {
                    json!({
                        "allow": value,
                        "persist": false,
                        "remember": false,
                    })
                } else {
                    Value::Bool(value)
                }),
                cancelled: false,
            })
        }
        "select" => {
            let options = request
                .payload
                .get("options")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    "Invalid selection. Enter a number, label, or 'cancel'.".to_string()
                })?;

            if let Ok(index) = trimmed.parse::<usize>()
                && index > 0
                && index <= options.len()
            {
                let chosen = &options[index - 1];
                let value = chosen
                    .get("value")
                    .cloned()
                    .or_else(|| chosen.get("label").cloned())
                    .or_else(|| chosen.as_str().map(|s| Value::String(s.to_string())));
                return Ok(ExtensionUiResponse {
                    id: request.id.clone(),
                    value,
                    cancelled: false,
                });
            }

            let lowered = trimmed.to_lowercase();
            for option in options {
                if let Some(value_str) = option.as_str()
                    && value_str.to_lowercase() == lowered
                {
                    return Ok(ExtensionUiResponse {
                        id: request.id.clone(),
                        value: Some(Value::String(value_str.to_string())),
                        cancelled: false,
                    });
                }

                let label = option.get("label").and_then(Value::as_str).unwrap_or("");
                if !label.is_empty() && label.to_lowercase() == lowered {
                    let value = option.get("value").cloned().or_else(|| {
                        option
                            .get("label")
                            .and_then(Value::as_str)
                            .map(|s| Value::String(s.to_string()))
                    });
                    return Ok(ExtensionUiResponse {
                        id: request.id.clone(),
                        value,
                        cancelled: false,
                    });
                }

                if let Some(value_str) = option.get("value").and_then(Value::as_str)
                    && value_str.to_lowercase() == lowered
                {
                    return Ok(ExtensionUiResponse {
                        id: request.id.clone(),
                        value: Some(Value::String(value_str.to_string())),
                        cancelled: false,
                    });
                }
            }

            Err("Invalid selection. Enter a number, label, or 'cancel'.".to_string())
        }
        _ => Ok(ExtensionUiResponse {
            id: request.id.clone(),
            value: Some(Value::String(input.to_string())),
            cancelled: false,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::agent::{Agent, AgentConfig};
    use crate::config::Config;
    use crate::extensions::{ExtensionManager, JsExtensionLoadSpec, JsExtensionRuntimeHandle};
    use crate::extensions_js::PiJsRuntimeConfig;
    use crate::model::StreamEvent;
    use crate::models::ModelEntry;
    use crate::provider::{Context, InputType, Model, ModelCost, Provider, StreamOptions};
    use crate::session::{Session, SessionMessage};
    use crate::tools::ToolRegistry;
    use asupersync::runtime::RuntimeBuilder;
    use async_trait::async_trait;
    use futures::stream;
    use serde_json::json;
    use std::collections::HashMap;
    use std::path::Path;
    use std::pin::Pin;
    use std::time::Duration;

    type TestStream =
        Pin<Box<dyn futures::Stream<Item = crate::error::Result<StreamEvent>> + Send>>;
    type HostActionsHarness = (
        InteractiveExtensionHostActions,
        mpsc::Receiver<PiMsg>,
        Arc<Mutex<Session>>,
        Arc<Mutex<InteractiveAgent>>,
    );

    struct NoopProvider;

    #[async_trait]
    impl Provider for NoopProvider {
        fn name(&self) -> &'static str {
            "noop"
        }

        fn api(&self) -> &'static str {
            "noop"
        }

        fn model_id(&self) -> &'static str {
            "noop-model"
        }

        async fn stream(
            &self,
            _context: &Context<'_>,
            _options: &StreamOptions,
        ) -> crate::error::Result<TestStream> {
            Ok(Box::pin(stream::empty()))
        }
    }

    fn build_host_actions() -> HostActionsHarness {
        build_host_actions_with_capacity(8)
    }

    fn build_host_actions_with_capacity(capacity: usize) -> HostActionsHarness {
        let session = Arc::new(Mutex::new(Session::in_memory()));
        let provider: Arc<dyn Provider> = Arc::new(NoopProvider);
        let agent = Agent::new(
            provider,
            ToolRegistry::new(&[], Path::new("."), None),
            AgentConfig::default(),
        );
        let agent = Arc::new(Mutex::new(InteractiveAgent {
            plans: super::plan_commands::PlanController::default(),
            handle: crate::sdk::AgentSessionHandle::from_session_with_listeners(
                AgentSession::new(
                    agent,
                    Arc::clone(&session),
                    false,
                    crate::compaction::ResolvedCompactionSettings::default(),
                ),
                crate::sdk::EventListeners::default(),
            ),
        }));
        let (event_tx, event_rx) = mpsc::channel(capacity);
        (
            InteractiveExtensionHostActions {
                session: Arc::clone(&session),
                agent: Arc::clone(&agent),
                event_tx,
                extension_streaming: Arc::new(AtomicBool::new(false)),
                user_queue: Arc::new(StdMutex::new(InteractiveMessageQueue::new(
                    QueueMode::OneAtATime,
                    QueueMode::OneAtATime,
                ))),
                injected_queue: Arc::new(StdMutex::new(InjectedMessageQueue::new(
                    QueueMode::OneAtATime,
                    QueueMode::OneAtATime,
                ))),
                session_action_admission: SessionActionAdmissionGate::default(),
            },
            event_rx,
            session,
            agent,
        )
    }

    fn dummy_model_entry() -> ModelEntry {
        ModelEntry {
            model: Model {
                id: "noop-model".to_string(),
                name: "Noop Model".to_string(),
                api: "noop".to_string(),
                provider: "noop".to_string(),
                base_url: "https://example.invalid".to_string(),
                reasoning: false,
                input: vec![InputType::Text],
                cost: ModelCost {
                    audio: None,
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                },
                context_window: 8192,
                max_tokens: 1024,
                headers: HashMap::new(),
            },
            api_key: None,
            headers: HashMap::new(),
            auth_header: true,
            compat: None,
            oauth_config: None,
        }
    }

    fn agent_session_with_catalog(
        session: Arc<Mutex<Session>>,
        entries: Vec<ModelEntry>,
    ) -> AgentSession {
        let agent = Agent::new(
            Arc::new(NoopProvider),
            ToolRegistry::new(&[], Path::new("."), None),
            AgentConfig::default(),
        );
        let mut agent_session = AgentSession::new(
            agent,
            session,
            false,
            crate::compaction::ResolvedCompactionSettings::default(),
        );
        agent_session.extensions = Some(crate::extensions::ExtensionRegion::new(
            ExtensionManager::new(),
        ));
        agent_session.set_model_registry(crate::models::ModelRegistry::from_entries_for_tests(
            entries,
        ));
        agent_session
    }

    fn test_model_catalog() -> crate::agent::ExtensionModelCatalog {
        let mut entries = vec![dummy_model_entry()];
        for (provider, id) in [
            ("openai", "gpt-4o"),
            ("openai", "fallback"),
            ("openai", "other"),
            ("anthropic", "claude-sonnet-4-5"),
            ("google", "gemini-2.5-pro"),
        ] {
            let mut entry = dummy_model_entry();
            entry.model.provider = provider.to_string();
            entry.model.id = id.to_string();
            entry.model.reasoning = true;
            entries.push(entry);
        }
        agent_session_with_catalog(Arc::new(Mutex::new(Session::in_memory())), entries)
            .extension_model_catalog()
    }

    fn route_entry(provider: &str, reasoning: bool) -> ModelEntry {
        let mut entry = dummy_model_entry();
        entry.model.provider = provider.to_string();
        entry.model.id = "vendor/shared".to_string();
        entry.model.api = "openai-completions".to_string();
        entry.model.base_url = format!("https://{provider}.invalid/v1");
        entry.model.reasoning = reasoning;
        entry.model.max_tokens = if reasoning { 2048 } else { 1024 };
        entry.api_key = Some(format!("fixture-{provider}"));
        entry
            .headers
            .insert("x-route".to_string(), provider.to_string());
        entry
    }

    fn model_selection_app(
        entries: Vec<ModelEntry>,
        available: Vec<ModelEntry>,
        runtime_handle: RuntimeHandle,
        cwd: &Path,
    ) -> (PiApp, mpsc::Receiver<PiMsg>) {
        let current = dummy_model_entry();
        let mut state = Session::in_memory();
        state.select_model(current.model.provider.clone(), current.model.id.clone());
        let agent_session = agent_session_with_catalog(Arc::new(Mutex::new(state)), entries);
        let (event_tx, event_rx) = mpsc::channel(64);
        let app = PiApp::from_agent_session(
            agent_session,
            Config {
                last_changelog_version: Some(crate::platform::VERSION.to_string()),
                ..Config::default()
            },
            ResourceLoader::empty(false),
            ResourceCliOptions {
                no_skills: true,
                no_prompt_templates: true,
                no_extensions: true,
                no_themes: true,
                skill_paths: Vec::new(),
                prompt_paths: Vec::new(),
                extension_paths: Vec::new(),
                theme_paths: Vec::new(),
            },
            cwd.to_path_buf(),
            current,
            Vec::new(),
            available,
            None,
            Vec::new(),
            event_tx,
            runtime_handle,
            false,
            false,
            Some(KeyBindings::new()),
            Vec::new(),
            Usage::default(),
            None,
            None,
        );
        (app, event_rx)
    }

    #[test]
    fn classic_extension_model_selection_keeps_declared_routes_and_metadata() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");
        runtime.block_on(async {
            for reverse in [false, true] {
                let temp = tempfile::TempDir::new().expect("tempdir");
                let native = route_entry("openrouter", false);
                let custom = route_entry("open-router", true);
                let mut entries = vec![native.clone(), custom.clone()];
                if reverse {
                    entries.reverse();
                }
                let mut available = entries.clone();
                for entry in &mut available {
                    entry.model.base_url = "https://stale.invalid/v1".to_string();
                    entry.headers.clear();
                    entry.model.max_tokens = 1;
                }
                let (mut app, _events) =
                    model_selection_app(entries, available, runtime.handle(), temp.path());
                let extension = app
                    .extensions
                    .as_ref()
                    .expect("extension manager")
                    .session_handle()
                    .expect("installed classic adapter");
                for target in [&custom, &native, &custom] {
                    let origin = app.session_action_admission.capture_origin();
                    let held_agent = app.agent.try_lock().expect("hold outer agent lock");
                    asupersync::time::timeout(
                        asupersync::time::wall_now(),
                        Duration::from_millis(100),
                        extension.set_model(
                            target.model.provider.clone(),
                            target.model.id.clone(),
                            Some(origin.clone()),
                        ),
                    )
                    .await
                    .expect("model selection must not wait for the outer agent lock")
                    .expect("select declared route");
                    drop(held_agent);
                    let state = extension.get_state().await;
                    assert_eq!(state["model"]["provider"], target.model.provider);
                    assert_eq!(state["model"]["baseUrl"], target.model.base_url);
                    assert_eq!(state["model"]["maxTokens"], target.model.max_tokens);
                    extension
                        .set_thinking_level("high".to_string(), Some(origin.clone()))
                        .await
                        .expect("set target thinking level");
                    assert_eq!(
                        extension.get_thinking_level().await.as_deref(),
                        Some(if target.model.reasoning {
                            "high"
                        } else {
                            "off"
                        }),
                    );
                    app.sync_runtime_selection_from_session_header()
                        .expect("install selected route");
                    assert_eq!(app.model_entry.model.base_url, target.model.base_url);
                    {
                        let agent = app.agent.try_lock().expect("selected runtime");
                        assert_eq!(agent.provider().name(), target.model.provider);
                        assert_eq!(agent.provider().model_id(), target.model.id);
                        assert_eq!(agent.stream_options().headers, target.headers);
                        assert_eq!(
                            agent.stream_options().max_tokens,
                            Some(target.model.max_tokens),
                        );
                    }
                    let before = app.session.try_lock().expect("session").entries.len();
                    extension
                        .set_model(
                            format!(" {} ", target.model.provider.to_ascii_uppercase()),
                            format!(" {} ", target.model.id.to_ascii_uppercase()),
                            Some(origin),
                        )
                        .await
                        .expect("reselect the same declared route");
                    assert_eq!(
                        app.session.try_lock().expect("session").entries.len(),
                        before
                    );
                    assert_eq!(
                        extension.get_model().await,
                        (
                            Some(target.model.provider.clone()),
                            Some(target.model.id.clone()),
                        ),
                    );
                }
            }
        });
    }

    #[test]
    fn classic_extension_selection_rejects_missing_targets_and_sees_catalog_refresh() {
        let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
        runtime.block_on(async {
            let temp = tempfile::TempDir::new().expect("tempdir");
            let native = route_entry("openrouter", false);
            let mut unavailable = route_entry("open-router", true);
            unavailable.model.id = "vendor/other".to_string();
            unavailable.api_key = None;
            let (mut app, _events) = model_selection_app(
                vec![unavailable, native.clone()],
                vec![native.clone()],
                runtime.handle(),
                temp.path(),
            );
            let extension = app
                .extensions
                .as_ref()
                .expect("extension manager")
                .session_handle()
                .expect("installed classic adapter");
            let origin = app.session_action_admission.capture_origin();
            extension
                .set_model(
                    native.model.provider.clone(),
                    native.model.id.clone(),
                    Some(origin.clone()),
                )
                .await
                .expect("select native route");
            app.sync_runtime_selection_from_session_header()
                .expect("install native route");
            let before = {
                let session = app.session.try_lock().expect("session");
                json!({ "header": session.header, "entries": session.entries })
            };
            for (provider, model) in [
                ("open-router", "vendor/shared"),
                ("open-router", "vendor/missing"),
                (" ", "vendor/shared"),
                ("open-router", " "),
            ] {
                let error = extension
                    .set_model(
                        provider.to_string(),
                        model.to_string(),
                        Some(origin.clone()),
                    )
                    .await
                    .expect_err("missing and blank targets must fail");
                let diagnostic = error.to_string();
                assert!(
                    diagnostic.contains("non-empty")
                        || diagnostic.contains("ctx.modelRegistry.find"),
                );
                let session = app.session.try_lock().expect("session");
                assert_eq!(
                    json!({ "header": session.header, "entries": session.entries }),
                    before,
                );
                assert_eq!(
                    app.agent.try_lock().expect("runtime").provider().name(),
                    "openrouter",
                );
            }
            let custom = route_entry("open-router", true);
            {
                let mut agent = app.agent.try_lock().expect("agent");
                let mut registry = agent
                    .handle
                    .session()
                    .model_registry()
                    .expect("catalog")
                    .clone();
                registry
                    .merge_extension_entries(vec![custom.clone()])
                    .expect("add a declared provider model");
                agent.handle.session_mut().set_model_registry(registry);
            }
            extension
                .set_model(
                    custom.model.provider.clone(),
                    custom.model.id.clone(),
                    Some(origin),
                )
                .await
                .expect("existing adapter sees the refreshed catalog");
            assert_eq!(
                extension.get_state().await["model"]["baseUrl"],
                custom.model.base_url,
            );
            app.sync_runtime_selection_from_session_header()
                .expect("install newly registered route");
            let agent = app.agent.try_lock().expect("selected runtime");
            assert_eq!(agent.provider().name(), "open-router");
            assert_eq!(agent.stream_options().headers, custom.headers);
            assert_eq!(
                agent.stream_options().max_tokens,
                Some(custom.model.max_tokens),
            );
        });
    }

    #[test]
    fn format_generic_confirm_sanitizes_hostile_title_on_one_line() {
        let request = ExtensionUiRequest::new(
            "req-confirm",
            "confirm",
            json!({
                "title": "Approve\nforged\u{1b}]0;owned\u{7}\u{009b}31mred",
                "message": "Continue?",
            }),
        )
        .with_extension_id(Some("trusted-extension".to_string()));

        assert_eq!(
            format_extension_ui_prompt(&request),
            "[trusted-extension] confirm: Approve forgedred\nContinue?\n\nEnter yes/no, or 'cancel'."
        );
    }

    #[test]
    fn format_generic_select_sanitizes_hostile_option_label_on_one_line() {
        let request = ExtensionUiRequest::new(
            "req-select",
            "select",
            json!({
                "title": "Choose",
                "options": [{
                    "label": "First\nforged\u{009d}0;owned\u{009c}\tvisible",
                    "value": "first",
                }],
            }),
        )
        .with_extension_id(Some("trusted-extension".to_string()));

        assert_eq!(
            format_extension_ui_prompt(&request),
            "[trusted-extension] select: Choose\n  1) First forged visible\n\nEnter a number, label, or 'cancel'."
        );
    }

    #[test]
    fn confirmation_numbers_match_picker_choices_and_preserve_legacy_aliases() {
        for request in [
            ExtensionUiRequest::new("numeric-confirm", "confirm", json!({})),
            ExtensionUiRequest::new_capability_prompt(
                "numeric-capability",
                "test-extension",
                "exec",
                json!({}),
            ),
        ] {
            for (input, allow) in [("1", true), ("2", false), ("0", false), ("no", false)] {
                let response = parse_extension_ui_response(&request, input)
                    .expect("displayed and legacy numeric choices must parse");
                assert_eq!(response.id, request.id);
                assert!(!response.cancelled);
                let expected = if request.is_capability_prompt() {
                    json!({"allow": allow, "persist": false, "remember": false})
                } else {
                    json!(allow)
                };
                assert_eq!(response.value, Some(expected), "input: {input}");
            }

            for invalid in ["3", "-1", "", "2nd"] {
                assert!(
                    parse_extension_ui_response(&request, invalid).is_err(),
                    "out-of-range or incomplete input must not resolve: {invalid:?}"
                );
            }
            let cancelled = parse_extension_ui_response(&request, "cancel")
                .expect("cancel remains a dismissal");
            assert!(cancelled.cancelled);
            assert!(cancelled.value.is_none());
        }
    }

    #[test]
    fn interactive_extension_session_get_messages_includes_custom_messages() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let session = Arc::new(Mutex::new(Session::in_memory()));
            let cx = Cx::for_request();
            {
                let mut guard = session.lock(&cx).await.expect("lock session");
                guard.append_message(SessionMessage::Custom {
                    custom_type: "note".to_string(),
                    content: "hello".to_string(),
                    display: true,
                    details: Some(json!({ "from": "test" })),
                    timestamp: Some(1),
                });
            }

            let ext_session = InteractiveExtensionSession {
                session,
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            let messages = ext_session.get_messages().await;
            assert!(
                messages.iter().any(|message| {
                    matches!(
                        message,
                        SessionMessage::Custom {
                            custom_type,
                            content,
                            display,
                            details,
                            ..
                        } if custom_type == "note"
                            && content == "hello"
                            && *display
                            && details.as_ref().and_then(|value| value.get("from").and_then(Value::as_str))
                                == Some("test")
                    )
                }),
                "expected custom message in interactive extension session messages, got {messages:?}"
            );
        });
    }

    #[test]
    fn interactive_extension_session_set_name_inherits_cancelled_context_when_locked() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let session = Arc::new(Mutex::new(Session::in_memory()));
            let ext_session = InteractiveExtensionSession {
                session: Arc::clone(&session),
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            let hold_cx = Cx::for_request();
            let held_guard = session.lock(&hold_cx).await.expect("lock session");

            let ambient_cx = Cx::for_testing();
            ambient_cx.set_cancel_requested(true);
            let _current = Cx::set_current(Some(ambient_cx));
            let inner = asupersync::time::timeout(
                asupersync::time::wall_now(),
                Duration::from_millis(100),
                ext_session.set_name(
                    "cancelled-name".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                ),
            )
            .await;
            let outcome = inner.expect("cancelled helper should finish before timeout");
            let err = outcome.expect_err("lock acquisition should honor inherited cancellation");
            let message = err.to_string();
            assert!(
                message.contains("session lock failed")
                    || message.contains("session action admission lock failed"),
                "unexpected error: {err}"
            );

            drop(held_guard);

            let cx = Cx::for_request();
            let guard = session.lock(&cx).await.expect("lock session");
            assert_eq!(guard.get_name(), None);
        });
    }

    #[test]
    fn idle_send_message_trigger_turn_enqueues_continue() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let (actions, mut event_rx, session, agent) = build_host_actions();

            actions
                .send_message(
                    ExtensionSendMessage {
                        extension_id: Some("ext".to_string()),
                        custom_type: "note".to_string(),
                        content: "continue-now".to_string(),
                        display: false,
                        details: None,
                        deliver_as: Some(ExtensionDeliverAs::Steer),
                        trigger_turn: true,
                    },
                    Some(actions.session_action_admission.capture_origin()),
                )
                .await
                .expect("send_message");

            let queued = event_rx.try_recv().expect("continue should be queued");
            let queued_session_id = match queued {
                PiMsg::EnqueuePendingInput {
                    session_id,
                    input: PendingInput::Continue,
                } => session_id,
                other => panic!("unexpected queued event: {other:?}"),
            };

            let cx = Cx::for_request();
            let session_guard = session.lock(&cx).await.expect("lock session");
            assert_eq!(queued_session_id, session_guard.header.id);
            assert!(
                session_guard
                    .to_messages_for_current_path()
                    .iter()
                    .any(|msg| {
                        matches!(
                            msg,
                            ModelMessage::Custom(CustomMessage { custom_type, content, .. })
                                if custom_type == "note" && content == "continue-now"
                        )
                    })
            );
            drop(session_guard);

            let agent_guard = agent.lock(&cx).await.expect("lock agent");
            assert!(agent_guard.messages().iter().any(|msg| {
                matches!(
                    msg,
                    ModelMessage::Custom(CustomMessage { custom_type, content, .. })
                        if custom_type == "note" && content == "continue-now"
                )
            }));
        });
    }

    #[test]
    fn idle_message_never_waits_for_agent_while_holding_session_action_authority() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");
        runtime.block_on(async {
            let (actions, mut event_rx, session, agent) = build_host_actions();
            let held_agent = agent.try_lock().expect("hold agent during recovery");
            let outcome = asupersync::time::timeout(
                asupersync::time::wall_now(),
                Duration::from_millis(100),
                actions.send_message(
                    note_message("must not cross recovery"),
                    Some(actions.session_action_admission.capture_origin()),
                ),
            )
            .await
            .expect("idle extension action must not wait for the recovery-owned Agent");
            let error = outcome.expect_err("busy Agent must refuse idle mutation");
            assert!(error.to_string().contains("agent busy"), "{error}");
            assert!(event_rx.try_recv().is_err());
            assert!(held_agent.messages().is_empty());
            assert!(session.try_lock().expect("session").entries.is_empty());

            // Recovery can now acquire its action permit without waiting
            // for an extension that in turn waits for this Agent owner.
            let cx = Cx::for_request();
            let permit = asupersync::time::timeout(
                asupersync::time::wall_now(),
                Duration::from_millis(100),
                actions.session_action_admission.acquire(&cx),
            )
            .await
            .expect("action authority must have been released")
            .expect("recovery authority");
            drop(permit);
            drop(held_agent);
        });
    }

    #[test]
    fn idle_send_message_next_turn_ignores_trigger_turn() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let (actions, mut event_rx, _session, _agent) = build_host_actions();

            actions
                .send_message(
                    ExtensionSendMessage {
                        extension_id: Some("ext".to_string()),
                        custom_type: "note".to_string(),
                        content: "defer".to_string(),
                        display: false,
                        details: None,
                        deliver_as: Some(ExtensionDeliverAs::NextTurn),
                        trigger_turn: true,
                    },
                    Some(actions.session_action_admission.capture_origin()),
                )
                .await
                .expect("send_message");

            assert!(
                event_rx.try_recv().is_err(),
                "nextTurn should stay deferred even when triggerTurn is set"
            );
        });
    }

    #[test]
    fn streaming_send_message_preserves_display_note_under_backpressure() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let (actions, mut event_rx, _session, _agent) = build_host_actions_with_capacity(1);
            actions.extension_streaming.store(true, Ordering::SeqCst);
            actions
                .event_tx
                .try_send(PiMsg::System("busy".to_string()))
                .expect("fill bounded event channel");

            let send_message = actions.send_message(
                ExtensionSendMessage {
                    extension_id: Some("ext".to_string()),
                    custom_type: "note".to_string(),
                    content: "visible".to_string(),
                    display: true,
                    details: None,
                    deliver_as: Some(ExtensionDeliverAs::Steer),
                    trigger_turn: false,
                },
                Some(actions.session_action_admission.capture_origin()),
            );
            let recv_cx = Cx::for_request();
            let recv_messages = async {
                let first = event_rx.recv(&recv_cx).await.expect("busy message");
                let second = event_rx.recv(&recv_cx).await.expect("display note");
                (first, second)
            };

            let (result, (first, second)) = futures::join!(send_message, recv_messages);

            result.expect("send_message");
            assert!(matches!(first, PiMsg::System(text) if text == "busy"));
            assert!(matches!(
                second,
                PiMsg::SessionSystemNote {
                    owner_session_id,
                    message,
                } if !owner_session_id.is_empty() && message == "visible"
            ));
        });
    }

    #[test]
    fn idle_send_message_preserves_display_and_continue_under_backpressure() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let (actions, mut event_rx, _session, _agent) = build_host_actions_with_capacity(1);
            actions
                .event_tx
                .try_send(PiMsg::System("busy".to_string()))
                .expect("fill bounded event channel");

            let send_message = actions.send_message(
                ExtensionSendMessage {
                    extension_id: Some("ext".to_string()),
                    custom_type: "note".to_string(),
                    content: "continue-now".to_string(),
                    display: true,
                    details: None,
                    deliver_as: Some(ExtensionDeliverAs::Steer),
                    trigger_turn: true,
                },
                Some(actions.session_action_admission.capture_origin()),
            );
            let recv_cx = Cx::for_request();
            let recv_messages = async {
                let first = event_rx.recv(&recv_cx).await.expect("busy message");
                let second = event_rx.recv(&recv_cx).await.expect("display note");
                let third = event_rx.recv(&recv_cx).await.expect("continue enqueue");
                (first, second, third)
            };

            let (result, (first, second, third)) = futures::join!(send_message, recv_messages);

            result.expect("send_message");
            assert!(matches!(first, PiMsg::System(text) if text == "busy"));
            assert!(matches!(
                second,
                PiMsg::SessionSystemNote {
                    owner_session_id,
                    message,
                } if !owner_session_id.is_empty() && message == "continue-now"
            ));
            assert!(matches!(
                third,
                PiMsg::EnqueuePendingInput {
                    session_id,
                    input: PendingInput::Continue,
                } if !session_id.is_empty()
            ));
        });
    }

    #[test]
    fn idle_send_user_message_preserves_text_under_backpressure() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let (actions, mut event_rx, _session, _agent) = build_host_actions_with_capacity(1);
            actions
                .event_tx
                .try_send(PiMsg::System("busy".to_string()))
                .expect("fill bounded event channel");

            let send_message = actions.send_user_message(
                ExtensionSendUserMessage {
                    extension_id: Some("ext".to_string()),
                    text: "hello from extension".to_string(),
                    deliver_as: None,
                },
                Some(actions.session_action_admission.capture_origin()),
            );
            let recv_cx = Cx::for_request();
            let recv_messages = async {
                let first = event_rx.recv(&recv_cx).await.expect("busy message");
                let second = event_rx.recv(&recv_cx).await.expect("user input enqueue");
                (first, second)
            };

            let (result, (first, second)) = futures::join!(send_message, recv_messages);

            result.expect("send_user_message");
            assert!(matches!(first, PiMsg::System(text) if text == "busy"));
            assert!(matches!(
                second,
                PiMsg::EnqueuePendingInput {
                    session_id,
                    input: PendingInput::GeneratedText(text),
                } if !session_id.is_empty() && text == "hello from extension"
            ));
        });
    }

    #[test]
    fn set_thinking_level_clamps_and_dedupes_for_non_reasoning_models() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let mut entry = dummy_model_entry();
            entry.model.reasoning = false;
            let session = Arc::new(Mutex::new(Session::in_memory()));
            let ext_session = InteractiveExtensionSession {
                session: Arc::clone(&session),
                model_entry: Arc::new(StdMutex::new(entry)),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            ext_session
                .set_thinking_level(
                    "high".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect("first thinking update");
            ext_session
                .set_thinking_level(
                    "high".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect("second thinking update");

            let cx = Cx::for_request();
            let guard = session.lock(&cx).await.expect("lock session");
            assert_eq!(guard.header.thinking_level.as_deref(), Some("off"));
            let thinking_changes = guard
                .entries_for_current_path()
                .iter()
                .filter(|entry| {
                    matches!(entry, crate::session::SessionEntry::ThinkingLevelChange(_))
                })
                .count();
            assert_eq!(thinking_changes, 1);
        });
    }

    #[test]
    fn set_thinking_level_does_not_clamp_against_stale_shared_model() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let session = Arc::new(Mutex::new(Session::in_memory()));
            {
                let cx = Cx::for_request();
                let mut guard = session.lock(&cx).await.expect("lock session");
                guard.append_model_change("anthropic".to_string(), "claude-sonnet-4-5".to_string());
                guard.set_model_header(
                    Some("anthropic".to_string()),
                    Some("claude-sonnet-4-5".to_string()),
                    None,
                );
            }

            let ext_session = InteractiveExtensionSession {
                session: Arc::clone(&session),
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            ext_session
                .set_thinking_level(
                    "high".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect("thinking update should preserve requested level");

            let cx = Cx::for_request();
            let guard = session.lock(&cx).await.expect("lock session");
            assert_eq!(guard.header.thinking_level.as_deref(), Some("high"));
            let thinking_changes = guard
                .entries_for_current_path()
                .iter()
                .filter(|entry| {
                    matches!(entry, crate::session::SessionEntry::ThinkingLevelChange(_))
                })
                .count();
            assert_eq!(thinking_changes, 1);
        });
    }

    #[test]
    fn set_model_avoids_duplicate_history_for_same_target() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let session = Arc::new(Mutex::new(Session::in_memory()));
            let ext_session = InteractiveExtensionSession {
                session: Arc::clone(&session),
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            ext_session
                .set_model(
                    "anthropic".to_string(),
                    "claude-sonnet-4-5".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect("first model update");
            ext_session
                .set_model(
                    "anthropic".to_string(),
                    "claude-sonnet-4-5".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect("second model update");

            let cx = Cx::for_request();
            let guard = session.lock(&cx).await.expect("lock session");
            let model_changes = guard
                .entries_for_current_path()
                .iter()
                .filter(|entry| matches!(entry, crate::session::SessionEntry::ModelChange(_)))
                .count();
            assert_eq!(model_changes, 1);
        });
    }

    #[test]
    fn extension_model_selection_retires_failover_and_fences_failed_persistence() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");
        runtime.block_on(async {
            let temp = tempfile::TempDir::new().expect("tempdir");
            let mut initial = Session::create_with_dir(Some(temp.path().to_path_buf()));
            initial.append_model_change("openai".to_string(), "primary".to_string());
            initial.append_model_change_with_role_and_failover(
                "openai".to_string(),
                "fallback".to_string(),
                Some("failover".to_string()),
                Some(crate::session::ModelChangeFailover {
                    primary_provider: "openai".to_string(),
                    primary_model_id: "primary".to_string(),
                    primary_thinking_level: Some("high".to_string()),
                    fallback_provider: "openai".to_string(),
                    fallback_model_id: "fallback".to_string(),
                    chain_position: Some(0),
                    cooldown_deadline: None,
                    cooldown_secs: Some(300),
                    lifecycle_id: Some("classic-selection".to_string()),
                }),
            );
            let session = Arc::new(Mutex::new(initial));
            let provider_admission = crate::agent::ProviderAdmissionGate::default();
            let ext_session = InteractiveExtensionSession {
                session: Arc::clone(&session),
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: true,
                provider_admission: provider_admission.clone(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };
            ext_session
                .set_model(
                    "openai".to_string(),
                    "fallback".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect("explicit fallback selection");
            let path = {
                let guard = session.try_lock().expect("session");
                assert!(
                    guard
                        .active_failover_provenance_for_current_path()
                        .is_none()
                );
                assert_eq!(
                    guard
                        .entries_for_current_path()
                        .iter()
                        .filter(|entry| {
                            matches!(entry, crate::session::SessionEntry::ModelChange(_))
                        })
                        .count(),
                    3
                );
                guard.path.clone().expect("saved selection")
            };
            let saved = Session::open(path.to_str().expect("path"))
                .await
                .expect("reopen explicit selection");
            assert!(
                saved
                    .active_failover_provenance_for_current_path()
                    .is_none()
            );
            assert_eq!(
                saved.effective_model_for_current_path(),
                Some(("openai".to_string(), "fallback".to_string()))
            );

            std::fs::rename(&path, path.with_extension("before-fault"))
                .expect("retain durable selection");
            std::fs::create_dir(&path).expect("block following save");
            let error = ext_session
                .set_model(
                    "openai".to_string(),
                    "other".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect_err("failed model persistence");
            assert!(error.is_session_persistence(), "{error}");
            assert!(
                provider_admission
                    .ensure_allowed()
                    .expect_err("same gate must fence provider entry")
                    .is_session_persistence()
            );
        });
    }

    #[test]
    fn set_model_dedupes_provider_alias_targets_without_rewriting_current_branch_state() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let session = Arc::new(Mutex::new(Session::in_memory()));
            {
                let cx = Cx::for_request();
                let mut guard = session.lock(&cx).await.expect("lock session");
                guard.append_model_change("google".to_string(), "gemini-2.5-pro".to_string());
                guard.set_model_header(
                    Some("google".to_string()),
                    Some("gemini-2.5-pro".to_string()),
                    None,
                );
            }
            let ext_session = InteractiveExtensionSession {
                session: Arc::clone(&session),
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            ext_session
                .set_model(
                    "gemini".to_string(),
                    "gemini-2.5-pro".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect("alias target should dedupe");

            let cx = Cx::for_request();
            let guard = session.lock(&cx).await.expect("lock session");
            let branch = guard.entries_for_current_path();
            let model_changes: Vec<_> = branch
                .iter()
                .filter_map(|entry| {
                    if let crate::session::SessionEntry::ModelChange(change) = entry {
                        Some((change.provider.as_str(), change.model_id.as_str()))
                    } else {
                        None
                    }
                })
                .collect();

            assert_eq!(model_changes, vec![("google", "gemini-2.5-pro")]);
            assert_eq!(guard.header.provider.as_deref(), Some("google"));
            assert_eq!(guard.header.model_id.as_deref(), Some("gemini-2.5-pro"));
        });
    }

    #[test]
    fn branch_local_model_and_thinking_state_follow_current_path() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let mut session_state = Session::in_memory();
            let root_id = session_state.append_message(SessionMessage::User {
                content: crate::model::UserContent::Text("root".to_string()),
                timestamp: Some(0),
            });
            session_state.append_model_change("openai".to_string(), "gpt-4o".to_string());
            let branch_a_thinking = session_state.append_thinking_level_change("low".to_string());
            session_state.set_model_header(
                Some("openai".to_string()),
                Some("gpt-4o".to_string()),
                Some("low".to_string()),
            );

            assert!(session_state.create_branch_from(&root_id));
            session_state
                .append_model_change("anthropic".to_string(), "claude-sonnet-4-5".to_string());
            session_state.append_thinking_level_change("high".to_string());
            session_state.set_model_header(
                Some("anthropic".to_string()),
                Some("claude-sonnet-4-5".to_string()),
                Some("high".to_string()),
            );

            assert!(session_state.navigate_to(&branch_a_thinking));

            let session = Arc::new(Mutex::new(session_state));
            let ext_session = InteractiveExtensionSession {
                session,
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            let state = ext_session.get_state().await;
            let (provider, model_id) = ext_session.get_model().await;
            let thinking_level = ext_session.get_thinking_level().await;

            assert_eq!(provider.as_deref(), Some("openai"));
            assert_eq!(model_id.as_deref(), Some("gpt-4o"));
            assert_eq!(thinking_level.as_deref(), Some("low"));
            assert_eq!(state["model"]["provider"], "openai");
            assert_eq!(state["model"]["id"], "gpt-4o");
            assert_eq!(state["thinkingLevel"], "low");
        });
    }

    #[test]
    fn branch_without_overrides_does_not_inherit_stale_header_state() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let mut session_state = Session::in_memory();
            let root_id = session_state.append_message(SessionMessage::User {
                content: crate::model::UserContent::Text("root".to_string()),
                timestamp: Some(0),
            });
            let branch_a_tip = session_state.append_message(SessionMessage::User {
                content: crate::model::UserContent::Text("branch-a".to_string()),
                timestamp: Some(0),
            });

            assert!(session_state.create_branch_from(&root_id));
            session_state
                .append_model_change("anthropic".to_string(), "claude-sonnet-4-5".to_string());
            session_state.append_thinking_level_change("high".to_string());
            session_state.set_model_header(
                Some("anthropic".to_string()),
                Some("claude-sonnet-4-5".to_string()),
                Some("high".to_string()),
            );

            assert!(session_state.navigate_to(&branch_a_tip));

            let session = Arc::new(Mutex::new(session_state));
            let ext_session = InteractiveExtensionSession {
                session,
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            let state = ext_session.get_state().await;
            let (provider, model_id) = ext_session.get_model().await;
            let thinking_level = ext_session.get_thinking_level().await;

            assert!(provider.is_none());
            assert!(model_id.is_none());
            assert!(thinking_level.is_none());
            assert!(state["model"].is_null());
            assert_eq!(state["thinkingLevel"], "off");
        });
    }

    #[test]
    fn set_model_and_thinking_dedupe_on_switched_branch() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let mut session_state = Session::in_memory();
            let root_id = session_state.append_message(SessionMessage::User {
                content: crate::model::UserContent::Text("root".to_string()),
                timestamp: Some(0),
            });
            session_state.append_model_change("openai".to_string(), "gpt-4o".to_string());
            let branch_a_thinking = session_state.append_thinking_level_change("low".to_string());
            session_state.set_model_header(
                Some("openai".to_string()),
                Some("gpt-4o".to_string()),
                Some("low".to_string()),
            );

            assert!(session_state.create_branch_from(&root_id));
            session_state
                .append_model_change("anthropic".to_string(), "claude-sonnet-4-5".to_string());
            session_state.append_thinking_level_change("high".to_string());
            session_state.set_model_header(
                Some("anthropic".to_string()),
                Some("claude-sonnet-4-5".to_string()),
                Some("high".to_string()),
            );

            assert!(session_state.navigate_to(&branch_a_thinking));

            let session = Arc::new(Mutex::new(session_state));
            let ext_session = InteractiveExtensionSession {
                session: Arc::clone(&session),
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            ext_session
                .set_model(
                    "openai".to_string(),
                    "gpt-4o".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect("same-branch model should dedupe");
            ext_session
                .set_thinking_level(
                    "low".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect("same-branch thinking should dedupe");

            let cx = Cx::for_request();
            let guard = session.lock(&cx).await.expect("lock session");
            let branch = guard.entries_for_current_path();
            let model_changes = branch
                .iter()
                .filter(|entry| matches!(entry, crate::session::SessionEntry::ModelChange(_)))
                .count();
            let thinking_changes = branch
                .iter()
                .filter(|entry| {
                    matches!(entry, crate::session::SessionEntry::ThinkingLevelChange(_))
                })
                .count();

            assert_eq!(model_changes, 1);
            assert_eq!(thinking_changes, 1);
        });
    }

    #[test]
    fn get_state_preserves_reserved_session_file_when_classic_bridge_takes_over() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            for save_enabled in [true, false] {
                let temp = tempfile::tempdir().expect("tempdir");
                let base = crate::extensions::safe_canonicalize(temp.path());
                let transcripts = base.join("transcripts");
                let mut stored = if save_enabled {
                    Session::create_with_dir(Some(transcripts.clone()))
                } else {
                    Session::in_memory()
                };
                stored.header.cwd = base.display().to_string();
                if save_enabled {
                    stored
                        .reserve_persistence_path()
                        .expect("reserve startup identity");
                }
                let expected = stored.session_file().map(Path::to_path_buf);
                assert_eq!(expected.is_some(), save_enabled);
                let session = Arc::new(Mutex::new(stored));
                let startup = crate::session::SessionHandle(Arc::clone(&session))
                    .get_state()
                    .await;
                let ext_session = InteractiveExtensionSession {
                    session: Arc::clone(&session),
                    model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                    model_catalog: test_model_catalog(),
                    is_streaming: Arc::new(AtomicBool::new(false)),
                    is_compacting: Arc::new(AtomicBool::new(false)),
                    config: Config::default(),
                    save_enabled,
                    provider_admission: crate::agent::ProviderAdmissionGate::default(),
                    session_action_admission: SessionActionAdmissionGate::default(),
                };

                let classic = ext_session.get_state().await;
                let expected_json = json!(expected.as_ref().map(|path| path.display().to_string()));
                assert_eq!(startup["sessionFile"], expected_json);
                assert_eq!(classic["sessionFile"], startup["sessionFile"]);
                assert_eq!(classic["sessionId"], startup["sessionId"]);
                assert!(session.try_lock().expect("session lock").path.is_none());
                assert!(
                    !transcripts.exists(),
                    "reading extension state must not materialize a transcript"
                );

                if let Some(expected) = expected {
                    let cx = Cx::current().unwrap_or_else(Cx::for_request);
                    {
                        let mut stored = session.lock(&cx).await.expect("session lock");
                        stored.set_name("Classic session identity");
                        stored.save().await.expect("first transcript save");
                        assert_eq!(stored.path.as_deref(), Some(expected.as_path()));
                    }
                    assert!(expected.is_file());
                    let persisted = ext_session.get_state().await;
                    assert_eq!(persisted["sessionFile"], classic["sessionFile"]);
                    assert_eq!(persisted["sessionId"], classic["sessionId"]);
                }
            }
        });
    }

    #[test]
    fn get_state_reports_configured_queue_modes() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let session = Arc::new(Mutex::new(Session::in_memory()));
            let ext_session = InteractiveExtensionSession {
                session,
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config {
                    steering_mode: Some("all".to_string()),
                    follow_up_mode: Some("one-at-a-time".to_string()),
                    ..Config::default()
                },
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            let state = ext_session.get_state().await;
            assert_eq!(state["steeringMode"], "all");
            assert_eq!(state["followUpMode"], "one-at-a-time");
        });
    }

    /// Regression guard for pi_agent_rust#138 (asupersync 0.3.9).
    ///
    /// `asupersync::sync::MutexGuard` became `!Send` in 0.3.9, so any future
    /// that holds one across an `.await` cannot be spawned. Every mutating
    /// `ExtensionSession` method holds the session lock across
    /// the shared persistence helper, which means the guard has to be an
    /// `OwnedMutexGuard`. Driving those methods through
    /// `RuntimeHandle::spawn` (`F: Future + Send + 'static`) on a
    /// multi-threaded runtime pins that property: reverting to a borrowed
    /// guard makes this test fail to compile, and running it end to end proves
    /// the save path still persists through the owned guard.
    #[test]
    fn ext_session_mutations_stay_send_across_save_await() {
        let runtime = RuntimeBuilder::multi_thread()
            .blocking_threads(1, 4)
            .build()
            .expect("runtime build");
        let handle = runtime.handle();

        runtime.block_on(async move {
            let dir = tempfile::Builder::new()
                .prefix("pi-ext-session-")
                .tempdir_in("/tmp")
                .unwrap_or_else(|_| tempfile::tempdir().expect("tempdir"));
            let session = Arc::new(Mutex::new(Session::create_with_dir(Some(
                dir.path().to_path_buf(),
            ))));
            let ext_session = InteractiveExtensionSession {
                session: Arc::clone(&session),
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                // Saving is what forces the guard across an await point.
                save_enabled: true,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };

            let origin = ext_session.session_action_admission.capture_origin();
            handle
                .spawn(async move {
                    ext_session
                        .set_name("spawned-session".to_string(), Some(origin.clone()))
                        .await
                        .expect("set_name");
                    ext_session
                        .append_message(
                            SessionMessage::User {
                                content: crate::model::UserContent::Text("hello".to_string()),
                                timestamp: Some(0),
                            },
                            Some(origin.clone()),
                        )
                        .await
                        .expect("append_message");
                    ext_session
                        .append_custom_entry(
                            "regression".to_string(),
                            Some(json!({"n": 1})),
                            Some(origin),
                        )
                        .await
                        .expect("append_custom_entry");
                })
                .await;

            let cx = Cx::for_request();
            let guard = session.lock(&cx).await.expect("lock session");
            assert_eq!(guard.get_name().as_deref(), Some("spawned-session"));
            assert!(
                guard.path.is_some(),
                "save() through the owned guard should have materialized a session file"
            );
            let custom_entries = guard
                .entries
                .iter()
                .filter(|entry| matches!(entry, crate::session::SessionEntry::Custom(_)))
                .count();
            assert_eq!(custom_entries, 1);
        });
    }

    fn note_message(content: &str) -> ExtensionSendMessage {
        ExtensionSendMessage {
            extension_id: Some("ext".to_string()),
            custom_type: "note".to_string(),
            content: content.to_string(),
            display: false,
            details: None,
            deliver_as: Some(ExtensionDeliverAs::Steer),
            trigger_turn: false,
        }
    }

    #[test]
    fn host_actions_reject_missing_and_stale_origins_without_queueing() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let (actions, mut event_rx, session, _agent) = build_host_actions();
            let missing = actions
                .send_message(note_message("missing"), None)
                .await
                .expect_err("missing origin");
            assert!(
                missing
                    .to_string()
                    .contains("missing trusted task provenance"),
                "unexpected missing-origin error: {missing}"
            );

            let stale = actions.session_action_admission.capture_origin();
            actions.session_action_admission.advance_generation();
            let stale_err = actions
                .send_message(note_message("stale"), Some(stale))
                .await
                .expect_err("stale origin");
            assert!(
                stale_err.to_string().contains("active Session changed"),
                "unexpected stale-origin error: {stale_err}"
            );

            let foreign = SessionActionAdmissionGate::default();
            let foreign_err = actions
                .send_user_message(
                    ExtensionSendUserMessage {
                        extension_id: Some("ext".to_string()),
                        text: "stale-user".to_string(),
                        deliver_as: Some(ExtensionDeliverAs::Steer),
                    },
                    Some(foreign.capture_origin()),
                )
                .await
                .expect_err("foreign origin");
            assert!(
                foreign_err.to_string().contains("active Session changed"),
                "unexpected foreign-origin error: {foreign_err}"
            );

            assert!(
                event_rx.try_recv().is_err(),
                "rejected actions must not enqueue UI input"
            );

            let cx = Cx::for_request();
            let guard = session.lock(&cx).await.expect("lock session");
            assert!(
                guard.to_messages_for_current_path().is_empty(),
                "rejected host actions must not append to the Session"
            );
        });
    }

    #[test]
    fn session_mutators_reject_stale_origin_and_allow_current_origin() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let session = Arc::new(Mutex::new(Session::in_memory()));
            let ext_session = InteractiveExtensionSession {
                session: Arc::clone(&session),
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: SessionActionAdmissionGate::default(),
            };
            let stale = ext_session.session_action_admission.capture_origin();
            ext_session.session_action_admission.advance_generation();

            let err = ext_session
                .set_name("from-old-session".to_string(), Some(stale.clone()))
                .await
                .expect_err("stale set_name");
            assert!(err.to_string().contains("active Session changed"), "{err}");
            let err = ext_session
                .append_custom_entry("stale-note".to_string(), None, Some(stale))
                .await
                .expect_err("stale append");
            assert!(err.to_string().contains("active Session changed"), "{err}");

            ext_session
                .set_name(
                    "from-new-session".to_string(),
                    Some(ext_session.session_action_admission.capture_origin()),
                )
                .await
                .expect("current origin");

            let cx = Cx::for_request();
            let guard = session.lock(&cx).await.expect("lock session");
            assert_eq!(guard.get_name().as_deref(), Some("from-new-session"));
            assert!(guard.entries.iter().all(|entry| {
                !matches!(
                    entry,
                    crate::session::SessionEntry::Custom(custom)
                        if custom.custom_type == "stale-note"
                )
            }));
        });
    }

    #[test]
    fn try_install_session_advances_generation_for_new_resume_and_fork() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async {
            let (actions, _, session, agent) = build_host_actions();
            let gate = actions.session_action_admission.clone();
            let mut previous = gate.generation();
            for saved_mode in ["off", "approved", "pending_approval"] {
                let raw_secret = "sk-abcdefghijklmnopqrstuvwxyz123456";
                let placeholder = {
                    let mut guard = agent.try_lock().expect("agent");
                    guard.plan_state().enter_planning();
                    let placeholder = guard
                        .secrets_transform_outbound_text(raw_secret)
                        .expect("learn source Session secret");
                    assert_ne!(guard.mask_secrets_text(raw_secret), raw_secret);
                    placeholder
                };
                let mut replacement = Session::in_memory();
                replacement.append_custom_entry(
                    "plan_mode".to_string(),
                    Some(json!({"mode": saved_mode})),
                );
                let stale = gate.capture_origin();
                crate::interactive::PiApp::try_install_session(
                    &session,
                    &agent,
                    &gate,
                    replacement,
                    Vec::new(),
                    None,
                    false,
                )
                .await
                .expect("install replacement session");
                assert_eq!(gate.generation(), previous + 1);
                previous = gate.generation();
                {
                    let guard = agent.try_lock().expect("replacement agent");
                    assert_eq!(guard.mask_secrets_text(raw_secret), raw_secret);
                    let inbound = guard
                        .restore_secrets_inbound(crate::model::ToolCall {
                            id: "new-session".to_string(),
                            name: "read".to_string(),
                            arguments: json!({"token": placeholder}),
                            thought_signature: None,
                        })
                        .expect("unknown placeholder remains literal");
                    assert_eq!(inbound.arguments["token"], placeholder);
                    assert_eq!(
                        guard.plan_state().mode(),
                        if saved_mode == "off" {
                            crate::plan::PlanMode::Off
                        } else {
                            crate::plan::PlanMode::Planning
                        },
                        "saved approval without a live proposal must remain read-only"
                    );
                }
                let err = actions
                    .send_message(note_message("crossed-transition"), Some(stale))
                    .await
                    .expect_err("pre-transition origin");
                assert!(err.to_string().contains("active Session changed"), "{err}");
            }

            actions
                .send_message(note_message("post-transition"), Some(gate.capture_origin()))
                .await
                .expect("current generation host action");
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn real_js_timer_and_promise_mutations_are_rejected_across_session_replacement() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");
        let runtime_handle = runtime.handle();

        runtime.block_on(async move {
            let temp_dir = tempfile::tempdir().expect("tempdir");
            let entry_path = temp_dir.path().join("delayed-interactive-session.mjs");
            std::fs::write(
                &entry_path,
                r#"
                export default function init(pi) {
                  pi.registerCommand("append-late", {
                    description: "append a custom Session entry",
                    handler: async () => {
                      await new Promise((resolve, reject) => {
                        setTimeout(() => {
                          Promise.resolve()
                            .then(() => pi.session("appendEntry", {
                              customType: "stale-js-note",
                              data: { owner: "source" }
                            }))
                            .then(resolve, reject);
                        }, 0);
                      });
                      return "appended";
                    }
                  });
                }
                "#,
            )
            .expect("write extension entry");

            let session = Arc::new(Mutex::new(Session::in_memory()));
            let admission = SessionActionAdmissionGate::default();
            let ext_session = InteractiveExtensionSession {
                session: Arc::clone(&session),
                model_entry: Arc::new(StdMutex::new(dummy_model_entry())),
                model_catalog: test_model_catalog(),
                is_streaming: Arc::new(AtomicBool::new(false)),
                is_compacting: Arc::new(AtomicBool::new(false)),
                config: Config::default(),
                save_enabled: false,
                provider_admission: crate::agent::ProviderAdmissionGate::default(),
                session_action_admission: admission.clone(),
            };

            let manager = ExtensionManager::new();
            let tools = Arc::new(ToolRegistry::new(&[], temp_dir.path(), None));
            let js_runtime = JsExtensionRuntimeHandle::start(
                PiJsRuntimeConfig {
                    cwd: temp_dir.path().display().to_string(),
                    ..Default::default()
                },
                tools,
                manager.clone(),
            )
            .await
            .expect("start js runtime");
            manager.set_js_runtime(js_runtime);
            manager.set_session_action_origin_source(admission.origin_source());
            manager.set_session(Arc::new(ext_session));
            manager
                .load_js_extensions(vec![
                    JsExtensionLoadSpec::from_entry_path(&entry_path).expect("spec"),
                ])
                .await
                .expect("load js extension");

            let cx = crate::agent_cx::AgentCx::for_request();
            let transition_permit = admission
                .acquire(cx.cx())
                .await
                .expect("transition admission");
            let delayed_manager = manager.clone();
            let hostcall = runtime_handle.spawn(async move {
                delayed_manager
                    .execute_command("append-late", "", 15_000)
                    .await
            });
            asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(50)).await;

            let replacement_session_id = {
                let mut guard = session.lock(cx.cx()).await.expect("session lock");
                *guard = Session::in_memory();
                guard.header.id.clone()
            };
            admission.advance_generation();
            drop(transition_permit);

            let err = hostcall
                .await
                .expect_err("stale real-JS timer/Promise Session mutation must be rejected");
            assert!(
                err.to_string().contains("active Session changed"),
                "unexpected real-JS timer/Promise mutation error: {err}"
            );

            let guard = session
                .lock(cx.cx())
                .await
                .expect("replacement session lock");
            assert_eq!(guard.header.id, replacement_session_id);
            assert!(guard.entries_for_current_path().iter().all(|entry| {
                !matches!(
                    entry,
                    crate::session::SessionEntry::Custom(custom)
                        if custom.custom_type == "stale-js-note"
                )
            }));
            drop(guard);

            let current_result = manager
                .execute_command("append-late", "", 5_000)
                .await
                .expect("current-generation real-JS mutation");
            assert_eq!(
                current_result,
                serde_json::Value::String("appended".to_string())
            );
        });
    }
}
