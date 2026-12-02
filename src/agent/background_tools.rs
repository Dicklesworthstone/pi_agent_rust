//! Owned tool dispatch for native background cells.
//!
//! A retained host owns no Agent and never calls a registry directly. Each call
//! constructs a private, side-effect-free execution view and enters the ordinary
//! Agent policy path. Shared plan/approval/registry state remains live; replacing
//! an authority revokes its leases before publication. Privacy is read afresh at
//! input, progress and result boundaries.

use super::{
    Agent, AgentConfig, AgentEvent, AgentEventHandler, AgentToolInvocationHost, ExtensionManager,
};
use crate::approval::{ApprovalMode, ApprovalState};
use crate::error::{Error, Result};
use crate::extensions::DangerousCommandClass;
use crate::jobs::JobSessionScope;
use crate::model::ToolCall;
use crate::plan::PlanState;
use crate::provider::Provider;
use crate::secrets::{SecretVault, SecretsMode};
use crate::tools::{SharedToolRegistry, ToolEffects, ToolInvocationHost, ToolOutput};
use async_trait::async_trait;
use serde_json::json;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

#[derive(Default)]
pub(super) struct Owner {
    epoch: Mutex<Arc<AtomicBool>>,
    vault: Mutex<SecretVault>,
    unavailable: AtomicBool,
}

impl Owner {
    pub(super) fn revoke(&self) {
        if let Ok(mut epoch) = self.epoch.lock() {
            epoch.store(true, Ordering::Release);
            *epoch = Arc::new(AtomicBool::new(false));
        } else {
            self.unavailable.store(true, Ordering::Release);
        }
    }

    pub(super) fn publish_vault(&self, vault: &SecretVault) {
        if let Ok(mut current) = self.vault.lock() {
            *current = vault.clone();
        } else {
            self.unavailable.store(true, Ordering::Release);
        }
    }

    fn lease(self: &Arc<Self>) -> Result<Lease> {
        let epoch = self
            .epoch
            .lock()
            .map(|epoch| Arc::clone(&epoch))
            .map_err(|_| revoked())?;
        let lease = Lease {
            owner: Arc::downgrade(self),
            epoch,
            stopped: Arc::new(AtomicBool::new(false)),
        };
        lease.check()?;
        Ok(lease)
    }
}

fn revoked() -> Error {
    Error::tool(
        "eval",
        "EVAL_BACKGROUND_REVOKED: the owning Agent or its tool authority is no longer available",
    )
}

#[derive(Clone)]
struct Lease {
    owner: Weak<Owner>,
    epoch: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
}

impl Lease {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    fn check(&self) -> Result<()> {
        let available = !self.stopped.load(Ordering::Acquire)
            && !self.epoch.load(Ordering::Acquire)
            && self
                .owner
                .upgrade()
                .is_some_and(|owner| !owner.unavailable.load(Ordering::Acquire));
        if !available {
            self.stop();
            return Err(revoked());
        }
        Ok(())
    }

    fn vault(&self) -> Result<SecretVault> {
        self.check()?;
        // No upgraded owner survives this synchronous block or any await.
        // In particular, a pending tool cannot keep a dropped Agent alive.
        let vault = {
            let owner = self.owner.upgrade().ok_or_else(revoked)?;
            let current = owner.vault.lock().map_err(|_| revoked())?;
            current.clone()
        };
        self.check()?;
        Ok(vault)
    }
}

struct ApprovalSnapshot {
    state: ApprovalState,
    mode: ApprovalMode,
    plan_yolo: bool,
    dual_confirm_classes: Vec<DangerousCommandClass>,
}

impl ApprovalSnapshot {
    fn capture(state: ApprovalState) -> Self {
        Self {
            mode: state.mode(),
            plan_yolo: state.plan_yolo(),
            dual_confirm_classes: state.dual_confirm_classes(),
            state,
        }
    }

    fn unchanged(&self) -> bool {
        self.state.mode() == self.mode
            && self.state.plan_yolo() == self.plan_yolo
            && self.state.dual_confirm_classes() == self.dual_confirm_classes
    }
}

/// One call's permission snapshot must survive approvals/hooks unchanged.
// The owning host itself remains usable: a later call evaluates the new policy.
pub(super) struct DispatchLease {
    lease: Lease,
    approval: Option<ApprovalSnapshot>,
}

impl DispatchLease {
    pub(super) fn check(&self) -> Result<()> {
        self.lease.check()?;
        if self
            .approval
            .as_ref()
            .is_some_and(|state| !state.unchanged())
        {
            return Err(Error::tool(
                "eval",
                "EVAL_BACKGROUND_POLICY_CHANGED: tool approval policy changed during admission; retry the tool call",
            ));
        }
        Ok(())
    }

    fn vault(&self) -> Result<SecretVault> {
        self.check()?;
        self.lease.vault()
    }
}

impl Agent {
    /// Foreground calls borrow their vault. Owned calls resolve the original
    /// Agent's latest publication and fail closed after authority revocation.
    pub(super) fn tool_privacy_vault(&self) -> Result<Cow<'_, SecretVault>> {
        self.background_dispatch.as_ref().map_or_else(
            || Ok(Cow::Borrowed(&self.secrets_vault)),
            |dispatch| dispatch.vault().map(Cow::Owned),
        )
    }
}

pub(super) fn export(
    agent: &Agent,
    on_event: AgentEventHandler,
    expected_session: &str,
) -> Result<Arc<dyn ToolInvocationHost>> {
    if agent.background_dispatch.is_some() {
        return Err(Error::tool(
            "eval",
            "EVAL_BACKGROUND_HOST_UNAVAILABLE: an owned dispatcher cannot export another host",
        ));
    }
    // Also refresh here for trusted native embedders before the first job.
    agent.background_tools.publish_vault(&agent.secrets_vault);
    let lease = agent.background_tools.lease()?;
    Ok(Arc::new(OwnedHost {
        provider: Arc::clone(&agent.provider),
        tools: agent.tools.clone(),
        config: agent.config.clone(),
        extensions: agent.extensions.clone(),
        scope: agent.job_session_scope.clone(),
        plan_state: agent.plan_state.clone(),
        expected_session: expected_session.to_string(),
        lease,
        on_event,
    }))
}

struct OwnedHost {
    provider: Arc<dyn Provider>,
    tools: SharedToolRegistry,
    config: AgentConfig,
    extensions: Option<ExtensionManager>,
    scope: JobSessionScope,
    plan_state: PlanState,
    expected_session: String,
    lease: Lease,
    on_event: AgentEventHandler,
}

impl OwnedHost {
    async fn check_session(&self, expected: &str) -> Result<()> {
        self.lease.check()?;
        if expected != self.expected_session {
            return Err(Error::tool(
                "eval",
                "EVAL_SESSION_CHANGED: background host received a different session owner",
            ));
        }
        crate::agent_cx::AgentCx::for_current_or_request()
            .checkpoint()
            .map_err(|_| Error::tool("eval", "EVAL_CANCELLED: background tool stopped"))?;
        let current = match self.scope.session_id().await {
            Ok(current) => current,
            Err(_) => {
                self.lease.stop();
                return Err(Error::tool(
                    "eval",
                    "EVAL_SESSION_UNAVAILABLE: background host owner is unavailable",
                ));
            }
        };
        self.lease.check()?;
        if current != self.expected_session
            || self.tools.snapshot().job_session_scope().instance_id() != self.scope.instance_id()
        {
            self.lease.stop();
            return Err(Error::tool(
                "eval",
                "EVAL_SESSION_CHANGED: background host cannot follow a session or registry replacement",
            ));
        }
        Ok(())
    }

    fn view(&self) -> Result<Agent> {
        self.lease.check()?;
        let mut view = Agent::with_unbound_tools(
            Arc::clone(&self.provider),
            self.tools.clone(),
            self.config.clone(),
        );
        view.job_session_scope = self.scope.clone();
        view.plan_state = self.plan_state.clone();
        view.extensions = self.extensions.clone();
        view.secrets_vault = self.lease.vault()?;
        view.config.stream_options.session_id = Some(self.expected_session.clone());
        view.background_dispatch = Some(DispatchLease {
            lease: self.lease.clone(),
            approval: self
                .config
                .approval_state
                .clone()
                .map(ApprovalSnapshot::capture),
        });
        Ok(view)
    }

    fn event_handler(&self) -> AgentEventHandler {
        let lease = self.lease.clone();
        let on_event = Arc::clone(&self.on_event);
        let masks = SecretsMode::from_setting(
            self.config
                .secrets
                .as_ref()
                .and_then(|settings| settings.mode.as_deref()),
        ) != SecretsMode::Off;
        Arc::new(move |mut event| {
            let Ok(vault) = lease.vault() else {
                // A retired owner cannot publish into a replacement session.
                return;
            };
            if masks {
                match &mut event {
                    AgentEvent::ToolExecutionStart { args, .. } => mask_arguments(args, &vault),
                    AgentEvent::ToolExecutionUpdate {
                        args,
                        partial_result,
                        ..
                    } => {
                        mask_arguments(args, &vault);
                        Agent::mask_tool_output_with_vault(partial_result, &vault);
                    }
                    AgentEvent::ToolExecutionEnd { result, .. } => {
                        Agent::mask_tool_output_with_vault(result, &vault);
                    }
                    _ => {}
                }
            }
            on_event(event);
        })
    }

    async fn execute(
        &self,
        call: ToolCall,
        expected_session: &str,
        parallel_only: bool,
    ) -> Result<ToolOutput> {
        self.check_session(expected_session).await?;
        let view = self.view()?;
        let host = AgentToolInvocationHost::new(&view, self.event_handler());
        let mut result = host
            .execute_call(call, expected_session, parallel_only)
            .await?;
        self.check_session(expected_session).await?;
        // A foreground request may have discovered opaque credentials while
        // this tool awaited. Its result must use that latest vault too.
        if SecretsMode::from_setting(
            self.config
                .secrets
                .as_ref()
                .and_then(|settings| settings.mode.as_deref()),
        ) != SecretsMode::Off
        {
            Agent::mask_tool_output_with_vault(&mut result, &self.lease.vault()?);
        }
        Ok(result)
    }
}

fn mask_arguments(arguments: &mut serde_json::Value, vault: &SecretVault) {
    *arguments = crate::secrets::mask_known_json(arguments, vault).unwrap_or_else(|_| {
        json!({
            "schema": crate::secrets::SECRETS_SCHEMA,
            "argumentsOmitted": true,
            "reason": "background tool arguments could not be projected safely",
        })
    });
}

#[async_trait]
impl ToolInvocationHost for OwnedHost {
    async fn check_background_session(&self, expected_session: &str) -> Result<()> {
        self.check_session(expected_session).await
    }

    fn background_privacy(
        &self,
        expected_session: &str,
    ) -> Result<crate::text_completion::AuxiliaryPrivacySnapshot> {
        self.lease.check()?;
        if expected_session != self.expected_session {
            return Err(Error::tool(
                "eval",
                "EVAL_SESSION_CHANGED: background privacy belongs to another session",
            ));
        }
        Ok(
            crate::text_completion::AuxiliaryPrivacySnapshot::with_vault(
                crate::text_completion::AuxiliaryPrivacy::from_settings(
                    self.config.secrets.as_ref(),
                ),
                &self.lease.vault()?,
            ),
        )
    }

    async fn call_tool(&self, call: ToolCall, expected_session: &str) -> Result<ToolOutput> {
        self.execute(call, expected_session, false).await
    }

    fn tool_effects(&self, call: &ToolCall) -> ToolEffects {
        if self.lease.check().is_err()
            || matches!(call.name.as_str(), "eval" | "xdev")
            || call.name.starts_with("__pi_")
        {
            return ToolEffects::write();
        }
        Agent::effects_for_call_in_registry(&self.tools.snapshot(), call)
    }

    fn tool_parallelism(&self) -> usize {
        super::compatible_tool_parallelism_limit()
    }

    async fn call_tool_parallel(
        &self,
        call: ToolCall,
        expected_session: &str,
    ) -> Result<ToolOutput> {
        self.execute(call, expected_session, true).await
    }
}

#[cfg(test)]
mod tests;
