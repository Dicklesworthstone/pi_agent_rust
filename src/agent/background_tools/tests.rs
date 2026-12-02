//! Retained dispatch keeps the owning Agent's ordinary tool boundary.

use crate::agent::{
    Agent, AgentConfig, AgentEvent, AgentEventHandler, AgentSession, AgentToolInvocationHost,
    ToolApprovalDecision, ToolApprovalHandler,
};
use crate::approval::{ApprovalMode, ApprovalState};
use crate::compaction::ResolvedCompactionSettings;
use crate::error::{Error, Result};
use crate::model::{ContentBlock, StreamEvent, TextContent, ToolCall};
use crate::provider::{Context, Provider, StreamOptions};
use crate::secrets::SecretsSettings;
use crate::session::Session;
use crate::tools::{
    Tool, ToolEffects, ToolInvocationContext, ToolInvocationHost, ToolOutput, ToolRegistry,
    ToolUpdate,
};
use asupersync::sync::Notify;
use async_trait::async_trait;
use futures::future::{Either, select};
use serde_json::{Value, json};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
struct NoopProvider;

#[async_trait]
#[allow(clippy::unnecessary_literal_bound)]
impl Provider for NoopProvider {
    fn name(&self) -> &str {
        "background-host-test"
    }

    fn api(&self) -> &str {
        "background-host-test"
    }

    fn model_id(&self) -> &str {
        "original-model"
    }

    async fn stream(
        &self,
        _context: &Context<'_>,
        _options: &StreamOptions,
    ) -> Result<Pin<Box<dyn futures::Stream<Item = Result<StreamEvent>> + Send>>> {
        Ok(Box::pin(futures::stream::empty()))
    }
}

struct Suspension {
    entered: AtomicBool,
    released: AtomicBool,
    changed: Notify,
}

impl Default for Suspension {
    fn default() -> Self {
        Self {
            entered: AtomicBool::new(false),
            released: AtomicBool::new(false),
            changed: Notify::new(),
        }
    }
}

impl Suspension {
    async fn pause(&self) {
        self.entered.store(true, Ordering::SeqCst);
        self.changed.notify_waiters();
        self.changed
            .wait_until(|| self.released.load(Ordering::SeqCst))
            .await;
    }

    async fn wait_entered(&self) {
        self.changed
            .wait_until(|| self.entered.load(Ordering::SeqCst))
            .await;
    }

    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        self.changed.notify_waiters();
    }
}

#[derive(Clone)]
struct Probe {
    effects: ToolEffects,
    calls: Arc<AtomicUsize>,
    inputs: Arc<Mutex<Vec<Value>>>,
    nested_host_seen: Arc<AtomicBool>,
    suspension: Arc<Suspension>,
}

#[async_trait]
#[allow(clippy::unnecessary_literal_bound)]
impl Tool for Probe {
    fn name(&self) -> &str {
        "probe"
    }

    fn label(&self) -> &str {
        "Retained host probe"
    }

    fn description(&self) -> &str {
        "Records invocation and echoes its value"
    }

    fn parameters(&self) -> Value {
        json!({"type":"object", "properties":{"value":{"type":"string"}}})
    }

    fn effects(&self) -> ToolEffects {
        self.effects
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        input: Value,
        on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> Result<ToolOutput> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inputs
            .lock()
            .expect("probe inputs")
            .push(input.clone());
        if input["pause"] == true {
            self.suspension.pause().await;
        }
        let content = vec![ContentBlock::Text(TextContent::new(
            input["value"].as_str().unwrap_or("probe-ok"),
        ))];
        if let Some(on_update) = on_update {
            on_update(ToolUpdate {
                content: content.clone(),
                details: Some(input.clone()),
            });
        }
        Ok(ToolOutput {
            content,
            details: Some(input),
            is_error: false,
        })
    }

    async fn execute_with_invocation(
        &self,
        tool_call_id: &str,
        input: Value,
        on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
        context: ToolInvocationContext<'_>,
    ) -> Result<ToolOutput> {
        if context.host.is_some() {
            self.nested_host_seen.store(true, Ordering::SeqCst);
        }
        self.execute(tool_call_id, input, on_update).await
    }
}

fn fixture(effects: ToolEffects, config: AgentConfig) -> Result<(tempfile::TempDir, Agent, Probe)> {
    let root = tempfile::tempdir()?;
    let probe = Probe {
        effects,
        calls: Arc::new(AtomicUsize::new(0)),
        inputs: Arc::new(Mutex::new(Vec::new())),
        nested_host_seen: Arc::new(AtomicBool::new(false)),
        suspension: Arc::new(Suspension::default()),
    };
    let mut tools = ToolRegistry::new(&[], root.path(), None);
    tools.push(Box::new(probe.clone()));
    Ok((
        root,
        Agent::new(Arc::new(NoopProvider), tools, config),
        probe,
    ))
}

fn runtime() -> asupersync::runtime::Runtime {
    asupersync::runtime::RuntimeBuilder::current_thread()
        .build()
        .expect("retained host test runtime")
}

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: format!("retained-host-{}", uuid::Uuid::new_v4().simple()),
        name: name.into(),
        arguments,
        thought_signature: None,
    }
}

fn no_events() -> AgentEventHandler {
    Arc::new(|_| {})
}

async fn retain(agent: &Agent) -> Result<(String, Arc<dyn ToolInvocationHost>)> {
    let owner = agent.job_session_scope().session_id().await?;
    let host = AgentToolInvocationHost::new(agent, no_events())
        .background_host(&owner)
        .await?;
    Ok((owner, host))
}

fn assert_refused(result: Result<ToolOutput>) {
    if let Ok(output) = result {
        assert!(
            output.is_error,
            "refused dispatch returned success: {output:?}"
        );
    }
}

fn output_text(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(|part| match part {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct BorrowedOnlyHost;

#[async_trait]
impl ToolInvocationHost for BorrowedOnlyHost {
    async fn call_tool(&self, _call: ToolCall, _expected_session: &str) -> Result<ToolOutput> {
        Err(Error::tool("fixture", "no fixture tool is installed"))
    }
}

#[test]
fn ordinary_custom_hosts_cannot_silently_acquire_background_authority() {
    runtime().block_on(async {
        let host = BorrowedOnlyHost;
        assert!(host.background_host("owner").await.is_err());
        assert!(host.check_background_session("owner").await.is_err());
        assert!(host.background_privacy("owner").is_err());
    });
}

#[test]
fn retained_privacy_composition_preserves_a_live_block_policy() {
    use crate::text_completion::{AuxiliaryPrivacy, AuxiliaryPrivacySnapshot};

    let settings = |mode: &str| SecretsSettings {
        mode: Some(mode.into()),
        extra_patterns: Some(vec!["retained_private_canary".into()]),
    };
    let admission = AuxiliaryPrivacySnapshot::from_privacy(AuxiliaryPrivacy::from_settings(Some(
        &settings("obfuscate"),
    )));
    let live = AuxiliaryPrivacySnapshot::from_privacy(AuxiliaryPrivacy::from_settings(Some(
        &settings("block"),
    )));
    let combined = admission.and(live);
    assert!(
        combined
            .project_inputs(&["retained_private_canary"])
            .is_err()
    );
    assert!(
        combined
            .project_json(&json!({"value":"retained_private_canary"}))
            .is_err()
    );
}

#[test]
fn retained_host_outlives_the_borrow_and_keeps_the_enabled_tool_boundary() -> Result<()> {
    let (_root, mut agent, probe) = fixture(ToolEffects::read(), AgentConfig::default())?;
    runtime().block_on(async {
        let (owner, host) = retain(&agent).await?;
        agent.set_system_prompt(Some("the original borrow has ended".into()));
        let output = host
            .call_tool(call("probe", json!({"value":"retained-call"})), &owner)
            .await?;
        assert!(!output.is_error);
        assert_eq!(output_text(&output), "retained-call");
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        assert!(!probe.nested_host_seen.load(Ordering::SeqCst));
        assert_refused(host.call_tool(call("absent", json!({})), &owner).await);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        Ok(())
    })
}

#[test]
fn retained_host_cannot_reenter_eval_or_renew_its_own_authority() -> Result<()> {
    let (_root, agent, probe) = fixture(ToolEffects::read(), AgentConfig::default())?;
    runtime().block_on(async {
        let (owner, host) = retain(&agent).await?;
        for name in ["eval", "xdev", "__pi_call_tool", "__pi_parallel"] {
            let error = host
                .call_tool(call(name, json!({})), &owner)
                .await
                .expect_err("recursive dispatch must be rejected");
            assert!(error.to_string().contains("EVAL_BRIDGE_RECURSION"));
        }
        assert!(host.background_host(&owner).await.is_err());
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        let output = host.call_tool(call("probe", json!({})), &owner).await?;
        assert!(!output.is_error);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        Ok(())
    })
}

#[test]
fn retained_host_observes_live_plan_and_approval_modes() -> Result<()> {
    let approval = ApprovalState::new(ApprovalMode::Yolo, false, Vec::new());
    let (_root, agent, probe) = fixture(
        ToolEffects::write(),
        AgentConfig {
            approval_state: Some(approval.clone()),
            ..AgentConfig::default()
        },
    )?;
    runtime().block_on(async {
        let (owner, host) = retain(&agent).await?;
        assert!(
            !host
                .call_tool(call("probe", json!({})), &owner)
                .await?
                .is_error
        );
        agent.plan_state().enter_planning();
        assert_refused(host.call_tool(call("probe", json!({})), &owner).await);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        agent.plan_state().exit();
        approval.set_mode(ApprovalMode::AlwaysAsk);
        assert_refused(host.call_tool(call("probe", json!({})), &owner).await);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        approval.set_mode(ApprovalMode::Yolo);
        assert!(
            !host
                .call_tool(call("probe", json!({})), &owner)
                .await?
                .is_error
        );
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
        Ok(())
    })
}

#[test]
fn retained_host_rechecks_owner_after_suspended_approval() -> Result<()> {
    for mutation in [
        "drop",
        "same-session-reset",
        "approval-handler",
        "cost-account",
    ] {
        let approval_gate = Arc::new(Suspension::default());
        let gate = Arc::clone(&approval_gate);
        let approve: ToolApprovalHandler = Arc::new(move |_| {
            let gate = Arc::clone(&gate);
            Box::pin(async move {
                gate.pause().await;
                ToolApprovalDecision::Allow
            })
        });
        let (_root, agent, probe) = fixture(
            ToolEffects::write(),
            AgentConfig {
                tool_approval: Some(approve),
                ..AgentConfig::default()
            },
        )?;
        let mut agent = Some(agent);
        runtime().block_on(async {
            let (owner, host) = retain(agent.as_ref().expect("live owner")).await?;
            let pending = Box::pin(host.call_tool(call("probe", json!({})), &owner));
            let Either::Right(((), pending)) =
                select(pending, Box::pin(approval_gate.wait_entered())).await
            else {
                return Err(Error::tool(
                    "eval",
                    "dispatch completed before its approval gate",
                ));
            };
            assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
            match mutation {
                "drop" => drop(agent.take()),
                "same-session-reset" => {
                    let live = agent.as_mut().expect("live owner");
                    let mode = live.plan_state().mode();
                    live.reset_session_scoped_state(mode);
                }
                "approval-handler" => {
                    agent.as_mut().expect("live owner").set_tool_approval(None);
                }
                "cost-account" => {
                    agent.as_mut().expect("live owner").set_cost_budget(Some(
                        crate::cost::CostBudget::new(None, Some(10.0), 0.0)?,
                    ));
                }
                _ => unreachable!(),
            }
            approval_gate.release();
            assert_refused(pending.await);
            assert_eq!(probe.calls.load(Ordering::SeqCst), 0, "{mutation}");
            assert!(host.check_background_session(&owner).await.is_err());
            assert_refused(host.call_tool(call("probe", json!({})), &owner).await);
            assert_eq!(probe.calls.load(Ordering::SeqCst), 0, "{mutation}");
            Ok::<_, Error>(())
        })?;
    }
    Ok(())
}

#[test]
fn retained_host_rejects_approval_from_before_a_live_policy_tightening() -> Result<()> {
    let approval = ApprovalState::new(ApprovalMode::Write, false, Vec::new());
    let gate = Arc::new(Suspension::default());
    let waiting = Arc::clone(&gate);
    let handler: ToolApprovalHandler = Arc::new(move |_| {
        let waiting = Arc::clone(&waiting);
        Box::pin(async move {
            waiting.pause().await;
            ToolApprovalDecision::Allow
        })
    });
    // An arbitrary executing tool still prompts under Write mode. Its old
    // callback cannot authorize a call after policy changes during that await.
    let (_root, agent, probe) = fixture(
        ToolEffects::process(),
        AgentConfig {
            approval_state: Some(approval.clone()),
            tool_approval: Some(handler),
            ..AgentConfig::default()
        },
    )?;
    runtime().block_on(async {
        let (owner, host) = retain(&agent).await?;
        let pending = Box::pin(host.call_tool(call("probe", json!({})), &owner));
        let Either::Right(((), pending)) = select(pending, Box::pin(gate.wait_entered())).await
        else {
            return Err(Error::tool(
                "eval",
                "dispatch completed before its approval gate",
            ));
        };
        approval.set_mode(ApprovalMode::AlwaysAsk);
        gate.release();
        assert_refused(pending.await);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        // The host remains owned. A new call evaluates and asks under the
        // stricter policy, using a fresh approval admission snapshot.
        host.check_background_session(&owner).await?;
        let fresh = host.call_tool(call("probe", json!({})), &owner).await?;
        assert!(!fresh.is_error);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        Ok(())
    })
}

#[test]
fn retained_host_does_not_recover_after_observing_a_different_session() -> Result<()> {
    let (_root, agent, probe) = fixture(ToolEffects::read(), AgentConfig::default())?;
    let current = Arc::new(Mutex::new("owner-a".to_owned()));
    let resolving = Arc::clone(&current);
    agent.job_session_scope().bind(Arc::new(move || {
        let id = resolving.lock().expect("current session").clone();
        Box::pin(async move { Some(id) })
    }));
    runtime().block_on(async {
        let (owner, host) = retain(&agent).await?;
        assert_eq!(owner, "owner-a");
        assert!(
            !host
                .call_tool(call("probe", json!({})), &owner)
                .await?
                .is_error
        );
        *current.lock().expect("current session") = "owner-b".into();
        assert!(host.check_background_session(&owner).await.is_err());
        *current.lock().expect("current session") = owner.clone();
        assert!(host.check_background_session(&owner).await.is_err());
        assert_refused(host.call_tool(call("probe", json!({})), &owner).await);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        let (fresh_owner, fresh) = retain(&agent).await?;
        assert!(
            !fresh
                .call_tool(call("probe", json!({})), &fresh_owner)
                .await?
                .is_error
        );
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
        Ok(())
    })
}

#[test]
fn retained_host_reads_new_vault_discoveries_before_progress_and_final_output() -> Result<()> {
    let (_root, mut agent, probe) = fixture(
        ToolEffects::read(),
        AgentConfig {
            secrets: Some(SecretsSettings {
                mode: Some("obfuscate".into()),
                ..SecretsSettings::default()
            }),
            ..AgentConfig::default()
        },
    )?;
    let progress = Arc::new(Mutex::new(Vec::<ToolOutput>::new()));
    let captured = Arc::clone(&progress);
    let on_event: AgentEventHandler = Arc::new(move |event| {
        if let AgentEvent::ToolExecutionUpdate { partial_result, .. } = event {
            captured.lock().expect("progress").push(partial_result);
        }
    });
    runtime().block_on(async {
        let owner = agent.job_session_scope().session_id().await?;
        let host = AgentToolInvocationHost::new(&agent, on_event)
            .background_host(&owner)
            .await?;
        let raw = "retained_opaque_value_f19a23b74";
        let admitted_privacy = host.background_privacy(&owner)?;
        assert_eq!(admitted_privacy.project_inputs(&[raw])?, vec![raw]);
        let pending =
            Box::pin(host.call_tool(call("probe", json!({"value":raw, "pause":true})), &owner));
        let Either::Right(((), pending)) =
            select(pending, Box::pin(probe.suspension.wait_entered())).await
        else {
            return Err(Error::tool(
                "eval",
                "dispatch completed before its tool gate",
            ));
        };
        agent.secrets_transform_outbound_text(&format!("API_KEY={raw}"))?;
        let placeholder = agent.mask_secrets_text(raw);
        assert_ne!(placeholder, raw, "fixture must discover an opaque secret");
        let live_projection = host.background_privacy(&owner)?.project_inputs(&[raw])?;
        assert_eq!(live_projection.len(), 1);
        assert!(!live_projection[0].contains(raw));
        assert!(!live_projection[0].contains(&placeholder));
        probe.suspension.release();
        let output = pending.await?;
        assert!(!output.is_error);
        assert!(!serde_json::to_string(&output)?.contains(raw));
        assert!(output_text(&output).contains(&placeholder));
        let updates = progress.lock().expect("progress").clone();
        assert!(!updates.is_empty());
        for update in updates {
            assert!(!serde_json::to_string(&update)?.contains(raw));
        }
        let restored = host
            .call_tool(call("probe", json!({"value":placeholder})), &owner)
            .await?;
        assert!(!restored.is_error);
        assert_eq!(
            probe.inputs.lock().expect("probe inputs").last().unwrap()["value"],
            raw
        );
        assert!(!serde_json::to_string(&restored)?.contains(raw));
        Ok(())
    })
}

#[test]
fn retained_dispatch_does_not_rebind_the_live_cost_or_model_scope() -> Result<()> {
    let original = crate::cost::CostBudget::new(None, Some(10.0), 0.0)?;
    let current = crate::cost::CostBudget::new(None, Some(20.0), 0.0)?;
    let (_root, agent, probe) = fixture(
        ToolEffects::read(),
        AgentConfig {
            cost_budget: Some(original),
            ..AgentConfig::default()
        },
    )?;
    runtime().block_on(async {
        let (owner, host) = retain(&agent).await?;
        let shared = agent.shared_tools();
        let registry = shared.snapshot();
        registry.cost_scope().set(Some(current.clone()));
        registry.model_scope().set("live-provider", "live-model");
        let live_model = registry.model_scope().current();
        let version = shared.version();
        let output = host.call_tool(call("probe", json!({})), &owner).await?;
        assert!(!output.is_error);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        assert!(registry.cost_scope().current().unwrap().same_tree(&current));
        assert_eq!(registry.model_scope().current(), live_model);
        assert_eq!(shared.version(), version);
        Ok(())
    })
}

#[test]
fn retained_host_preserves_extension_hooks_and_is_revoked_when_they_are_disabled() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("allowed.txt"), "original file body")?;
    std::fs::write(root.path().join("blocked.txt"), "must not be read")?;
    let extension = root.path().join("background-policy.mjs");
    std::fs::write(
        &extension,
        r#"export default function init(pi) {
  pi.on('tool_call', async (event) => {
    if (event.toolName === 'read' && event.input.path === 'blocked.txt') {
      return { block: true, reason: 'background hook veto' };
    }
  });
  pi.on('tool_result', async (event) => {
    if (event.toolName === 'read' && !event.isError) {
      return { content: [{ type: 'text', text: 'background result hook' }],
        details: { source: 'background-policy' } };
    }
  });
}
"#,
    )?;
    let agent = Agent::new(
        Arc::new(NoopProvider),
        ToolRegistry::new(&["read"], root.path(), None),
        AgentConfig::default(),
    );
    let mut session = AgentSession::new(
        agent,
        Arc::new(asupersync::sync::Mutex::new(Session::in_memory())),
        false,
        ResolvedCompactionSettings::default(),
    );
    runtime().block_on(async {
        session
            .enable_extensions(&[], root.path(), None, &[extension])
            .await?;
        let (owner, host) = retain(&session.agent).await?;
        let output = host
            .call_tool(call("read", json!({"path":"allowed.txt"})), &owner)
            .await?;
        assert!(!output.is_error);
        assert_eq!(output_text(&output), "background result hook");
        assert_eq!(
            output.details.as_ref().unwrap()["source"],
            "background-policy"
        );
        let blocked = host
            .call_tool(call("read", json!({"path":"blocked.txt"})), &owner)
            .await?;
        assert!(blocked.is_error);
        assert!(output_text(&blocked).contains("background hook veto"));
        assert!(!output_text(&blocked).contains("must not be read"));
        session
            .enable_extensions(&[], root.path(), None, &[])
            .await?;
        assert!(host.check_background_session(&owner).await.is_err());
        assert_refused(
            host.call_tool(call("read", json!({"path":"allowed.txt"})), &owner)
                .await,
        );
        let (fresh_owner, fresh) = retain(&session.agent).await?;
        let direct = fresh
            .call_tool(call("read", json!({"path":"allowed.txt"})), &fresh_owner)
            .await?;
        assert!(!direct.is_error);
        assert!(output_text(&direct).contains("original file body"));
        assert!(!output_text(&direct).contains("background result hook"));
        Ok(())
    })
}
