//! Public eval entry points, real kernels and the native jobs registry.

use super::*;
use crate::text_completion::AuxiliaryPrivacy;
use crate::tools::{JobsTool, Tool, ToolInvocationContext};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Poll, Waker};
use std::time::Duration;

#[derive(Default)]
struct Gate {
    open: AtomicBool,
    entered: AtomicUsize,
    waiter: Mutex<Option<Waker>>,
}

impl Gate {
    fn release(&self) {
        self.open.store(true, Ordering::Release);
        let waiter = self.waiter.lock().expect("gate waiter").take();
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    async fn wait(&self) {
        self.entered.fetch_add(1, Ordering::AcqRel);
        poll_fn(|cx| {
            if self.open.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            *self.waiter.lock().expect("gate waiter") = Some(cx.waker().clone());
            if self.open.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

#[derive(Clone)]
struct Host {
    owner: String,
    jobs: Arc<JobsTool>,
    gate: Arc<Gate>,
    after_output: Arc<Gate>,
    privacy: Arc<Mutex<AuxiliaryPrivacySnapshot>>,
    revoked: Arc<AtomicBool>,
    deny_controls: Arc<AtomicBool>,
    deny_retention: Arc<AtomicBool>,
    retained: Arc<AtomicUsize>,
    checks: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl ToolInvocationHost for Host {
    async fn call_tool(&self, call: ToolCall, expected_session: &str) -> Result<ToolOutput> {
        self.check_background_session(expected_session).await?;
        match call.name.as_str() {
            "jobs" => {
                if self.deny_controls.load(Ordering::Acquire) {
                    return Err(Error::tool("fixture", "jobs controls denied"));
                }
                self.jobs.execute(&call.id, call.arguments, None).await
            }
            "checkpoint" | "checkpoint_after_output" => {
                if call.name == "checkpoint" {
                    self.gate.wait().await;
                } else {
                    self.after_output.wait().await;
                }
                self.check_background_session(expected_session).await?;
                Ok(ToolOutput {
                    content: vec![ContentBlock::Text(TextContent::new("bridge-ok"))],
                    details: None,
                    is_error: false,
                })
            }
            _ => Err(Error::tool("fixture", "unexpected nested tool")),
        }
    }

    async fn background_host(&self, expected_session: &str) -> Result<Arc<dyn ToolInvocationHost>> {
        self.check_background_session(expected_session).await?;
        if self.deny_retention.load(Ordering::Acquire) {
            return Err(Error::tool("fixture", "host retention denied"));
        }
        self.retained.fetch_add(1, Ordering::AcqRel);
        Ok(Arc::new(self.clone()))
    }

    async fn check_background_session(&self, expected_session: &str) -> Result<()> {
        self.checks.fetch_add(1, Ordering::AcqRel);
        if expected_session != self.owner || self.revoked.load(Ordering::Acquire) {
            return Err(Error::tool("fixture", "background host revoked"));
        }
        Ok(())
    }

    fn background_privacy(&self, expected_session: &str) -> Result<AuxiliaryPrivacySnapshot> {
        if expected_session != self.owner || self.revoked.load(Ordering::Acquire) {
            return Err(Error::tool("fixture", "background host revoked"));
        }
        Ok(self.privacy.lock().expect("live privacy").clone())
    }
}

struct Harness {
    root: tempfile::TempDir,
    tool: EvalTool,
    host: Host,
    scope: crate::jobs::JobSessionScope,
}

impl Harness {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let owner = format!("eval-cell-job-{}", uuid::Uuid::new_v4().simple());
        let scope = crate::jobs::JobSessionScope::fixed(&owner);
        let mut tool = EvalTool::new(root.path());
        tool.completion_artifacts = root.path().join("artifacts");
        tool.bind_job_session_scope(scope.clone());
        let mut jobs = JobsTool::new();
        jobs.bind_job_session_scope(scope.clone());
        Ok(Self {
            root,
            tool,
            host: Host {
                owner,
                jobs: Arc::new(jobs),
                gate: Arc::new(Gate::default()),
                after_output: Arc::new(Gate::default()),
                privacy: Arc::new(Mutex::new(privacy())),
                revoked: Arc::new(AtomicBool::new(false)),
                deny_controls: Arc::new(AtomicBool::new(false)),
                deny_retention: Arc::new(AtomicBool::new(false)),
                retained: Arc::new(AtomicUsize::new(0)),
                checks: Arc::new(AtomicUsize::new(0)),
            },
            scope,
        })
    }

    async fn execute(&self, input: Value) -> Result<ToolOutput> {
        self.execute_with_privacy(input, privacy(), None).await
    }

    async fn execute_with_privacy(
        &self,
        input: Value,
        captured: AuxiliaryPrivacySnapshot,
        on_update: Option<super::super::output::Update>,
    ) -> Result<ToolOutput> {
        let protect = |parts: &[&str]| captured.project_inputs(parts);
        let snapshot = || captured.clone();
        self.tool
            .execute_with_invocation(
                "background-cell-fixture",
                input,
                on_update,
                ToolInvocationContext {
                    protect: &protect,
                    host: Some(&self.host),
                    snapshot_privacy: &snapshot,
                },
            )
            .await
    }

    async fn control(&self, action: &str, id: &str, timeout_ms: u64) -> Result<Value> {
        let output = self
            .host
            .jobs
            .execute(
                "top-level-jobs",
                json!({"action":action, "jobId":id, "timeoutMs":timeout_ms}),
                None,
            )
            .await?;
        assert!(!output.is_error);
        output
            .details
            .ok_or_else(|| Error::tool("fixture", "jobs response lost its snapshot"))
    }

    async fn settled(&self, id: &str) -> Result<Value> {
        let job = self.control("wait", id, 10_000).await?;
        assert_ne!(job["status"], "running", "{job}");
        Ok(job)
    }

    async fn gate_entered(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.host.gate.entered.load(Ordering::Acquire) == 0 {
            if Instant::now() >= deadline {
                return Err(Error::tool(
                    "fixture",
                    "kernel never entered its native bridge",
                ));
            }
            tick().await;
        }
        Ok(())
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.host.gate.release();
        self.host.after_output.release();
        if let Ok(jobs) = crate::jobs::list(&self.host.owner) {
            for job in jobs {
                let _ = crate::jobs::cancel(&self.host.owner, &job.id);
            }
        }
    }
}

fn runtime() -> asupersync::runtime::Runtime {
    asupersync::runtime::RuntimeBuilder::current_thread()
        .blocking_threads(1, 8)
        .build()
        .expect("background cell test runtime")
}

fn privacy() -> AuxiliaryPrivacySnapshot {
    AuxiliaryPrivacySnapshot::from_privacy(AuxiliaryPrivacy::default())
}

fn python_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn languages() -> Vec<&'static str> {
    if python_available() {
        vec!["js", "python"]
    } else {
        vec!["js"]
    }
}

async fn tick() {
    asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(10)).await;
}

fn job_id(output: &ToolOutput) -> String {
    assert!(!output.is_error, "{output:?}");
    let details = output.details.as_ref().expect("background acknowledgment");
    assert_eq!(details["schema"], ACK_SCHEMA);
    details["jobId"].as_str().expect("native job ID").to_owned()
}

fn text(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn result(job: &Value) -> ToolOutput {
    serde_json::from_value(job["result"].clone()).expect("complete native ToolOutput")
}

#[test]
fn background_cells_ack_before_completion_and_reuse_each_real_kernel() -> Result<()> {
    let _serial = crate::jobs::process_test_guard();
    for kernel in languages() {
        let harness = Harness::new()?;
        runtime().block_on(async {
            let setup = if kernel == "js" {
                "globalThis.cellValue = 40"
            } else {
                "cell_value = 40"
            };
            assert!(!harness.execute(json!({"kernel":kernel, "code":setup})).await?.is_error);
            let late_updates = Arc::new(AtomicUsize::new(0));
            let updates = Arc::clone(&late_updates);
            let code = if kernel == "js" {
                "console.log('before-job'); await tool.call('checkpoint', {}); globalThis.cellValue += 2; cellValue"
            } else {
                "print('before-job')\nawait tool.call('checkpoint', {})\ncell_value += 2\ncell_value"
            };
            let ack = harness
                .execute_with_privacy(
                    json!({"kernel":kernel, "code":code, "background":true, "timeout_secs":20}),
                    privacy(),
                    Some(Box::new(move |_| {
                        updates.fetch_add(1, Ordering::AcqRel);
                    })),
                )
                .await?;
            let id = job_id(&ack);
            assert_eq!(ack.details.as_ref().unwrap()["kernel"], kernel);
            assert_eq!(ack.details.as_ref().unwrap()["kernelMode"], "session");
            harness.gate_entered().await?;
            let running = harness.control("wait", &id, 0).await?;
            assert_eq!(running["status"], "running");
            assert_eq!(harness.host.retained.load(Ordering::Acquire), 1);
            let listing = harness.control("list", "", 0).await?;
            assert_eq!(listing["jobs"].as_array().unwrap().len(), 1);
            assert_eq!(running["result"]["details"]["schema"], "pi.host_job.progress.v1");
            assert!(running["result"].to_string().contains("before-job"));
            harness.host.gate.release();
            let finished = harness.settled(&id).await?;
            assert_eq!(finished["status"], "exited", "{finished}");
            let output = result(&finished);
            assert!(!output.is_error, "{output:?}");
            assert!(text(&output).contains("42"), "{output:?}");
            assert_eq!(late_updates.load(Ordering::Acquire), 0);
            let read = if kernel == "js" { "cellValue" } else { "cell_value" };
            let next = harness.execute(json!({"kernel":kernel, "code":read})).await?;
            assert!(!next.is_error, "{next:?}");
            assert!(text(&next).contains("42"), "{next:?}");
            assert_eq!(next.details.as_ref().unwrap()["cell"], 3);
            assert!(!crate::jobs::take_completion_notices(&harness.host.owner).is_empty());
            Ok::<_, Error>(())
        })?;
    }
    Ok(())
}

#[test]
fn background_per_call_and_abandoned_queued_reset_preserve_session_state() -> Result<()> {
    let _serial = crate::jobs::process_test_guard();
    for kernel in languages() {
        let harness = Harness::new()?;
        runtime().block_on(async {
            let setup = if kernel == "js" {
                "globalThis.cellValue = 7"
            } else {
                "cell_value = 7"
            };
            harness
                .execute(json!({"kernel":kernel, "code":setup}))
                .await?;
            let code = if kernel == "js" {
                "globalThis.cellValue = 99; await tool.call('checkpoint', {}); cellValue"
            } else {
                "cell_value = 99\nawait tool.call('checkpoint', {})\ncell_value"
            };
            let ack = harness
                .execute(json!({
                    "kernel":kernel, "kernel_mode":"per_call", "background":true,
                    "reset":true, "code":code, "timeout_secs":20,
                }))
                .await?;
            let id = job_id(&ack);
            harness.gate_entered().await?;
            let mut queued = Box::pin(harness.execute(json!({
                "kernel":kernel, "reset":true, "code":"",
            })));
            poll_fn(|cx| {
                assert!(Pin::new(&mut queued).poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            drop(queued);
            assert_eq!(harness.control("wait", &id, 0).await?["status"], "running");
            harness.host.gate.release();
            let finished = harness.settled(&id).await?;
            let output = result(&finished);
            assert!(!output.is_error, "{output:?}");
            assert_eq!(output.details.as_ref().unwrap()["kernelMode"], "per_call");
            assert_eq!(output.details.as_ref().unwrap()["stateRetained"], false);
            assert!(text(&output).contains("99"));
            let read = if kernel == "js" {
                "cellValue"
            } else {
                "cell_value"
            };
            let retained = harness
                .execute(json!({"kernel":kernel, "code":read}))
                .await?;
            assert!(!retained.is_error);
            assert!(text(&retained).contains('7'), "{retained:?}");
            assert_eq!(retained.details.as_ref().unwrap()["cell"], 2);
            Ok::<_, Error>(())
        })?;
    }
    Ok(())
}

#[test]
fn background_cancellation_discards_only_the_active_language_and_releases_admission() -> Result<()>
{
    let _serial = crate::jobs::process_test_guard();
    for kernel in languages() {
        let harness = Harness::new()?;
        runtime().block_on(async {
            let other = if kernel == "js" { "python" } else { "js" };
            let has_other = other == "js" || python_available();
            if has_other {
                let setup = if other == "js" { "globalThis.untouched = 73" } else { "untouched = 73" };
                harness.execute(json!({"kernel":other, "code":setup})).await?;
            }
            let code = if kernel == "js" {
                "globalThis.cancelledValue = 99; console.log('cancel-progress'); await tool.call('checkpoint', {}); 42"
            } else {
                "cancelled_value = 99\nprint('cancel-progress')\nawait tool.call('checkpoint', {})\n42"
            };
            let ack = harness.execute(json!({
                "kernel":kernel, "code":code, "background":true, "timeout_secs":20,
            })).await?;
            let id = job_id(&ack);
            harness.gate_entered().await?;
            let cancelled = harness.control("cancel", &id, 0).await?;
            assert_eq!(cancelled["status"], "killed", "{cancelled}");
            assert!(result(&cancelled).is_error);
            assert_eq!(cancelled["result"]["details"]["schema"], "pi.host_job.interrupted.v1");
            assert!(cancelled["result"].to_string().contains("cancel-progress"));
            let probe = if kernel == "js" {
                "typeof cancelledValue"
            } else {
                "'cancelled_value' in globals()"
            };
            let fresh = harness.execute(json!({"kernel":kernel, "code":probe})).await?;
            assert!(!fresh.is_error, "{fresh:?}");
            assert!(text(&fresh).contains(if kernel == "js" { "undefined" } else { "False" }));
            assert_eq!(fresh.details.as_ref().unwrap()["restarted"], true);
            if has_other {
                let other_state = harness.execute(json!({"kernel":other, "code":"untouched"})).await?;
                assert!(!other_state.is_error);
                assert!(text(&other_state).contains("73"));
                assert_eq!(other_state.details.as_ref().unwrap()["cell"], 2);
            }
            Ok::<_, Error>(())
        })?;
    }
    Ok(())
}

#[test]
fn background_timeout_includes_queueing_and_does_not_apply_queued_reset() -> Result<()> {
    let _serial = crate::jobs::process_test_guard();
    let harness = Harness::new()?;
    runtime().block_on(async {
        harness
            .execute(json!({"kernel":"js", "code":"globalThis.value = 17"}))
            .await?;
        let held = harness.tool.execution.lock().await;
        let ack = harness
            .execute(json!({
                "kernel":"js", "code":"globalThis.value = 99", "reset":true,
                "background":true, "timeout_secs":1,
            }))
            .await?;
        let id = job_id(&ack);
        let timed_out = harness.settled(&id).await?;
        assert_eq!(timed_out["status"], "timedOut", "{timed_out}");
        assert!(result(&timed_out).is_error);
        drop(held);
        let retained = harness
            .execute(json!({"kernel":"js", "code":"value"}))
            .await?;
        assert!(!retained.is_error);
        assert!(text(&retained).contains("17"));
        assert_eq!(retained.details.as_ref().unwrap()["cell"], 2);
        Ok(())
    })
}

#[test]
fn background_watchdog_revokes_pure_code_and_owner_shutdown_reaps_jobs() -> Result<()> {
    let _serial = crate::jobs::process_test_guard();
    for stop in ["host", "scope"] {
        let harness = Harness::new()?;
        runtime().block_on(async {
            let ack = harness.execute(json!({
                "kernel":"js", "background":true, "timeout_secs":20,
                "code":"globalThis.oldOwner = 1; console.log('quiet-started'); await sleep(100000); 42",
            })).await?;
            let id = job_id(&ack);
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let job = harness.control("wait", &id, 0).await?;
                if job["result"].to_string().contains("quiet-started") {
                    break;
                }
                assert!(Instant::now() < deadline, "quiet job did not start: {job}");
                tick().await;
            }
            assert_eq!(harness.host.gate.entered.load(Ordering::Acquire), 0);
            if stop == "host" {
                harness.host.revoked.store(true, Ordering::Release);
                let stopped = harness.settled(&id).await?;
                assert_eq!(stopped["status"], "failed", "{stopped}");
                assert!(result(&stopped).is_error);
                harness.host.revoked.store(false, Ordering::Release);
                let next = harness.execute(json!({"kernel":"js", "code":"typeof oldOwner"})).await?;
                assert!(!next.is_error);
                assert!(text(&next).contains("undefined"));
                assert_eq!(next.details.as_ref().unwrap()["restarted"], true);
            } else {
                harness.scope.begin_shutdown()?.finish().await?;
                let stopped = crate::jobs::wait_async(&harness.host.owner, &id, Duration::ZERO).await?;
                assert_eq!(stopped.status, "killed");
                assert!(stopped.output_complete);
                assert!(harness.execute(json!({"kernel":"js", "code":"1"})).await.is_err());
            }
            Ok::<_, Error>(())
        })?;
    }
    Ok(())
}

#[test]
fn background_refusals_and_unpublished_ack_do_not_reset_or_execute() -> Result<()> {
    let _serial = crate::jobs::process_test_guard();
    let harness = Harness::new()?;
    runtime().block_on(async {
        harness.execute(json!({"kernel":"js", "code":"globalThis.retained = 5"})).await?;
        let invalid = [
            json!({"kernel":"js", "background":null, "reset":true, "code":""}),
            json!({"kernel":"js", "background":"true", "reset":true, "code":""}),
            json!({"kernel":"js", "background":true, "reset":"yes", "code":""}),
            json!({"kernel":"bad", "background":true, "reset":true, "code":""}),
            json!({"kernel":"js", "background":true, "reset":true, "code":5}),
            json!({"kernel":"js", "background":true, "kernel_mode":"bad", "code":""}),
            json!({"kernel":"js", "background":true, "reset":true, "code":"", "ignored":"x".repeat(MAX_REQUEST_BYTES)}),
        ];
        for input in invalid {
            assert!(harness.execute(input).await.is_err());
        }
        assert_eq!(harness.host.retained.load(Ordering::Acquire), 0);
        harness.host.deny_controls.store(true, Ordering::Release);
        assert!(harness.execute(json!({
            "kernel":"js", "background":true, "reset":true, "code":"globalThis.retained = 99",
        })).await.is_err());
        harness.host.deny_controls.store(false, Ordering::Release);
        harness.host.deny_retention.store(true, Ordering::Release);
        assert!(harness.execute(json!({
            "kernel":"js", "background":true, "reset":true, "code":"globalThis.retained = 99",
        })).await.is_err());
        harness.host.deny_retention.store(false, Ordering::Release);
        assert!(crate::jobs::list(&harness.host.owner)?.is_empty());
        let settings = crate::secrets::SecretsSettings {
            mode: Some("obfuscate".into()),
            extra_patterns: Some(vec![r"pi\.eval\.background\.v1".into()]),
        };
        let screened = AuxiliaryPrivacySnapshot::from_privacy(
            AuxiliaryPrivacy::from_settings(Some(&settings)),
        );
        let refused = harness.execute_with_privacy(json!({
            "kernel":"js", "background":true, "reset":true, "code":"globalThis.retained = 99",
        }), screened, None).await;
        assert!(refused.unwrap_err().to_string().contains("EVAL_BACKGROUND_PRIVACY"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !crate::jobs::list(&harness.host.owner)?.is_empty() {
            assert!(Instant::now() < deadline, "unpublished native job survived refusal");
            tick().await;
        }
        assert!(crate::jobs::take_completion_notices(&harness.host.owner).is_empty());
        let retained = harness.execute(json!({"kernel":"js", "code":"retained", "background":false})).await?;
        assert!(!retained.is_error);
        assert!(text(&retained).contains('5'), "{retained:?}");
        assert_eq!(retained.details.as_ref().unwrap()["cell"], 2);
        Ok(())
    })
}

#[test]
fn background_queued_revocation_preserves_current_or_rebound_storage() -> Result<()> {
    let _serial = crate::jobs::process_test_guard();
    for stop in ["host", "rebind"] {
        let mut harness = Harness::new()?;
        runtime().block_on(async {
            harness
                .execute(json!({"kernel":"js", "code":"globalThis.value = 17"}))
                .await?;
            let original_admission = Arc::clone(&harness.tool.execution);
            let held = original_admission.lock().await;
            let ack = harness
                .execute(json!({
                    "kernel":"js", "background":true, "reset":true,
                    "code":"globalThis.value = 99", "timeout_secs":20,
                }))
                .await?;
            let id = job_id(&ack);
            let checks = harness.host.checks.load(Ordering::Acquire);
            let deadline = Instant::now() + Duration::from_secs(5);
            while harness.host.checks.load(Ordering::Acquire) < checks + 2 {
                assert!(Instant::now() < deadline, "queued owner was not watched");
                tick().await;
            }
            if stop == "host" {
                harness.host.revoked.store(true, Ordering::Release);
            } else {
                harness.tool.bind_job_session_scope(harness.scope.clone());
            }
            let stopped = harness.control("wait", &id, 5_000).await?;
            assert_eq!(stopped["status"], "failed", "{stopped}");
            assert!(result(&stopped).is_error);
            drop(held);
            harness.host.revoked.store(false, Ordering::Release);
            let probe = if stop == "host" {
                "value"
            } else {
                "typeof value"
            };
            let retained = harness
                .execute(json!({"kernel":"js", "code":probe}))
                .await?;
            assert!(!retained.is_error, "{retained:?}");
            let expected = if stop == "host" { "17" } else { "undefined" };
            assert!(text(&retained).contains(expected), "{retained:?}");
            assert_eq!(
                retained.details.as_ref().unwrap()["cell"],
                if stop == "host" { 2 } else { 1 },
            );
            Ok::<_, Error>(())
        })?;
    }
    Ok(())
}

#[test]
fn background_live_privacy_screens_late_discoveries_and_withholds_complete_results() -> Result<()> {
    let _serial = crate::jobs::process_test_guard();
    let secret = "opaque-late-credential";
    for kernel in languages() {
        for failure in [false, true] {
            let harness = Harness::new()?;
            runtime().block_on(async {
                let code = if kernel == "js" {
                    format!(
                        concat!(
                            "await tool.call('checkpoint', {{}}); ",
                            "const credential = ['opaque','late','credential'].join('-'); ",
                            "console.log(credential); ",
                            "await tool.call('checkpoint_after_output', {{}}); {}",
                        ),
                        if failure {
                            "throw new Error(credential)"
                        } else {
                            "credential"
                        },
                    )
                } else {
                    format!(
                        concat!(
                            "await tool.call('checkpoint', {{}})\n",
                            "credential = '-'.join(['opaque','late','credential'])\n",
                            "print(credential)\n",
                            "await tool.call('checkpoint_after_output', {{}})\n{}",
                        ),
                        if failure {
                            "raise RuntimeError(credential)"
                        } else {
                            "credential"
                        },
                    )
                };
                assert!(!code.contains(secret));
                let ack = harness
                    .execute(json!({
                        "kernel":kernel, "code":code, "background":true, "timeout_secs":20,
                    }))
                    .await?;
                let id = job_id(&ack);
                harness.gate_entered().await?;
                let mut vault = crate::secrets::SecretVault::default();
                crate::secrets::obfuscate(
                    secret,
                    &mut vault,
                    &[regex::Regex::new(secret).expect("literal fixture pattern")],
                );
                let reversible = vault.mask(secret);
                *harness
                    .host
                    .privacy
                    .lock()
                    .expect("publish newly discovered secret") =
                    AuxiliaryPrivacySnapshot::with_vault(
                        AuxiliaryPrivacy::from_settings(None),
                        &vault,
                    );
                harness.host.gate.release();
                let deadline = Instant::now() + Duration::from_secs(5);
                while harness.host.after_output.entered.load(Ordering::Acquire) == 0 {
                    assert!(Instant::now() < deadline, "cell did not publish progress");
                    tick().await;
                }
                let progress = harness.control("wait", &id, 0).await?;
                assert_eq!(progress["status"], "running");
                let preview = progress["result"].to_string();
                assert!(preview.contains("<pi-secret:redacted>"), "{preview}");
                assert!(!preview.contains(secret));
                assert!(!preview.contains(&reversible));
                harness.host.after_output.release();
                let finished = harness.settled(&id).await?;
                assert_eq!(finished["status"], "failed", "{finished}");
                assert!(text(&result(&finished)).contains("EVAL_BACKGROUND_RESULT_WITHHELD"));
                let artifact = std::fs::read_to_string(
                    finished["artifactPath"].as_str().expect("job artifact"),
                )?;
                for retained in [finished.to_string(), artifact] {
                    assert!(!retained.contains(secret));
                    assert!(!retained.contains(&reversible));
                }
                for notice in crate::jobs::take_completion_notices(&harness.host.owner) {
                    let retained = serde_json::to_string(&notice)?;
                    assert!(!retained.contains(secret));
                    assert!(!retained.contains(&reversible));
                }
                Ok::<_, Error>(())
            })?;
        }
    }
    Ok(())
}

#[test]
fn background_interruption_withdraws_progress_after_late_secret_discovery() -> Result<()> {
    let _serial = crate::jobs::process_test_guard();
    let secret = "opaque-interrupted-credential";
    for stop in ["cancel", "timeout"] {
        let harness = Harness::new()?;
        runtime().block_on(async {
            let code = concat!(
                "const credential = ['opaque','interrupted','credential'].join('-'); ",
                "console.log(credential); await tool.call('checkpoint', {}); 42",
            );
            assert!(!code.contains(secret));
            let ack = harness
                .execute(json!({
                    "kernel":"js", "code":code, "background":true,
                    "timeout_secs":if stop == "timeout" { 2 } else { 20 },
                }))
                .await?;
            let id = job_id(&ack);
            harness.gate_entered().await?;
            let before = harness.control("wait", &id, 0).await?;
            assert!(before["result"].to_string().contains(secret));
            let mut vault = crate::secrets::SecretVault::default();
            crate::secrets::obfuscate(
                secret,
                &mut vault,
                &[regex::Regex::new(secret).expect("literal fixture pattern")],
            );
            *harness.host.privacy.lock().expect("late discovered secret") =
                AuxiliaryPrivacySnapshot::with_vault(AuxiliaryPrivacy::from_settings(None), &vault);
            let finished = if stop == "cancel" {
                harness.control("cancel", &id, 0).await?
            } else {
                harness.settled(&id).await?
            };
            let expected = if stop == "cancel" {
                "killed"
            } else {
                "timedOut"
            };
            assert_eq!(finished["status"], expected, "{finished}");
            assert!(result(&finished).is_error);
            assert_ne!(
                finished["result"]["details"]["schema"], "pi.host_job.interrupted.v1",
                "unsafe partial output must be withdrawn",
            );
            let artifact =
                std::fs::read_to_string(finished["artifactPath"].as_str().expect("job artifact"))?;
            assert!(!finished.to_string().contains(secret));
            assert!(!artifact.contains(secret));
            for notice in crate::jobs::take_completion_notices(&harness.host.owner) {
                assert!(!serde_json::to_string(&notice)?.contains(secret));
            }
            Ok::<_, Error>(())
        })?;
    }
    Ok(())
}

#[test]
fn background_owner_revocation_interrupts_a_stalled_session_resolver() -> Result<()> {
    let _serial = crate::jobs::process_test_guard();
    let harness = Harness::new()?;
    runtime().block_on(async {
        let ack = harness.execute(json!({
            "kernel":"js", "background":true, "timeout_secs":30,
            "code":"globalThis.revokedValue = 73; console.log('resolver-live'); await tool.call('checkpoint', {}); 42",
        })).await?;
        let id = job_id(&ack);
        harness.gate_entered().await?;
        let resolver = Arc::new(Gate::default());
        let pending = Arc::clone(&resolver);
        let owner = harness.host.owner.clone();
        harness.scope.bind(Arc::new(move || {
            let pending = Arc::clone(&pending);
            let owner = owner.clone();
            Box::pin(async move {
                pending.wait().await;
                Some(owner)
            })
        }));
        let deadline = Instant::now() + Duration::from_secs(5);
        while resolver.entered.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < deadline, "session resolver was not polled");
            tick().await;
        }
        harness.host.revoked.store(true, Ordering::Release);
        // The public JobsTool also resolves the live scope. Use the already
        // captured owner to observe cleanup while that resolver stays blocked.
        let stopped = crate::jobs::wait_async(
            &harness.host.owner,
            &id,
            Duration::from_secs(5),
        ).await?;
        assert_eq!(stopped.status, "failed", "{stopped:?}");
        assert!(stopped.result.as_ref().expect("terminal result").is_error);
        assert!(!resolver.open.load(Ordering::Acquire));
        let owner = harness.host.owner.clone();
        harness.scope.bind(Arc::new(move || {
            let owner = owner.clone();
            Box::pin(async move { Some(owner) })
        }));
        harness.host.revoked.store(false, Ordering::Release);
        let fresh = harness.execute(json!({
            "kernel":"js", "code":"typeof revokedValue",
        })).await?;
        assert!(!fresh.is_error, "{fresh:?}");
        assert!(text(&fresh).contains("undefined"));
        assert_eq!(fresh.details.as_ref().unwrap()["restarted"], true);
        Ok(())
    })
}

#[test]
fn background_oversized_results_fail_without_retaining_raw_artifacts() -> Result<()> {
    let _serial = crate::jobs::process_test_guard();
    let harness = Harness::new()?;
    runtime().block_on(async {
        let ack = harness
            .execute(json!({
                "kernel":"js", "background":true, "timeout_secs":20,
                "code":"display('OVERSIZE-CANARY-' + 'z'.repeat(1100000), 'text/plain'); 42",
            }))
            .await?;
        let finished = harness.settled(&job_id(&ack)).await?;
        assert_eq!(finished["status"], "failed", "{finished}");
        assert!(result(&finished).is_error);
        assert!(text(&result(&finished)).contains("PI_JOBS_TASK_RESULT_WITHHELD"));
        assert!(!finished.to_string().contains("OVERSIZE-CANARY"));
        let path = finished["artifactPath"]
            .as_str()
            .expect("native job artifact");
        assert!(std::path::Path::new(path).starts_with(harness.root.path()));
        let artifact = std::fs::read_to_string(path)?;
        assert!(!artifact.contains("OVERSIZE-CANARY"));
        assert!(artifact.contains("PI_JOBS_TASK_RESULT_WITHHELD"));
        let next = harness
            .execute(json!({"kernel":"js", "code":"6 * 7"}))
            .await?;
        assert!(!next.is_error);
        assert!(text(&next).contains("42"));
        Ok(())
    })
}
