//! Native subprocess execution and acceptance of a delegated result.
//!
//! Process exit, protocol completion, typed-output acceptance and worktree
//! writeback are separate gates. No isolated edit reaches the parent before
//! all required gates pass. Dropping a pending run kills its process tree and
//! settles the hub lease; rejected worktrees remain available for inspection.
//! One request deadline covers launch, execution, validation and retries. It
//! gates mutation dispatch, including a cancellable wait for writeback, but
//! cannot interrupt synchronous Git/filesystem calls or arbitrary host callbacks
//! already running.

use super::deadline::Deadline;
use super::{
    AgentDefinition, LaunchAdmission, RevivalSpec, SchemaMode, SubagentResult, SubagentStatus,
    SubagentTask, UpdateCallback, append_bounded_line, child_args, child_depth,
    compile_output_schema, corrective_retry_task, emit_progress, protocol, validate_child_output,
};
use crate::agent_cx::AgentCx;
use crate::agent_hub::ChildKind;
use crate::worktree_iso::{IsoApplyMode, IsoBaseline, IsoHandle, IsoOutcome};
use futures::stream::{self, StreamExt};
use serde_json::Value;
use std::collections::BTreeMap;
#[cfg(not(any(unix, windows)))]
use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
#[cfg(any(not(any(unix, windows)), test))]
use std::sync::mpsc::{self, Receiver};
#[cfg(any(not(any(unix, windows)), test))]
use std::thread::{self, JoinHandle};
use std::time::Duration;
#[cfg(any(not(any(unix, windows)), test))]
use std::time::Instant;

mod ownership;
#[cfg(any(unix, windows))]
mod pipes;
pub(super) mod worker;
#[cfg(all(test, unix))]
mod writeback_tests;
use ownership::{HubLease, ProcessLease};

const DRAIN_BATCH: usize = 32;
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const CANCELLED: &str = "Parent cancellation propagated to child process.";

#[derive(Clone)]
struct TaskBaseline {
    workspace: Arc<IsoBaseline>,
    relative_cwd: PathBuf,
}

type BaselineCapture = Result<TaskBaseline, String>;

pub(super) struct ChildRunner {
    cwd: PathBuf,
    global_dir: PathBuf,
    child_binary: PathBuf,
    role_model_spec: Option<String>,
    parent_model: Option<crate::tools::ToolModelSelection>,
    cost_budget: Option<crate::cost::CostBudget>,
    workspace_roots: Option<super::workspace::CapturedRoots>,
    worker_model_selection: Option<super::model_selection::Selection>,
    worker_fallback_policy: Option<String>,
    worker_isolation: Option<Arc<super::worker::isolation::Capture>>,
    hub_kind: ChildKind,
    hub: crate::agent_hub::SharedHub,
    deadline: Deadline,
    revival: Option<(String, RevivalSpec)>,
    public_task: Option<String>,
    launch_admission: Option<LaunchAdmission>,
    foreground: bool,
    max_task_bytes: usize,
}

impl ChildRunner {
    pub(super) fn new(
        cwd: PathBuf,
        global_dir: PathBuf,
        child_binary: PathBuf,
        role_model_spec: Option<String>,
        hub_kind: ChildKind,
        deadline: Deadline,
    ) -> Self {
        Self {
            cwd,
            global_dir,
            child_binary,
            role_model_spec,
            parent_model: None,
            cost_budget: None,
            workspace_roots: None,
            worker_model_selection: None,
            worker_fallback_policy: None,
            worker_isolation: None,
            hub_kind,
            hub: crate::agent_hub::current_registry(),
            deadline,
            revival: None,
            public_task: None,
            launch_admission: None,
            foreground: true,
            max_task_bytes: super::task_file::MAX_BYTES,
        }
    }

    pub(super) const fn into_background(mut self) -> Self {
        self.foreground = false;
        self
    }

    pub(super) fn with_task_limit(mut self, limit: usize) -> Self {
        self.max_task_bytes = limit.min(super::task_file::MAX_BYTES);
        self
    }

    pub(super) fn with_public_task(mut self, task: Option<String>) -> Self {
        self.public_task = task;
        self
    }

    pub(super) fn with_launch_admission(mut self, admission: Option<LaunchAdmission>) -> Self {
        self.launch_admission = admission;
        self
    }

    fn public_result(&self, mut result: SubagentResult) -> SubagentResult {
        let task = self
            .revival
            .as_ref()
            .map_or(self.public_task.as_deref(), |(_, launch)| {
                launch.public_task()
            });
        if let Some(task) = task {
            result.task = task.to_string();
        }
        result
    }

    pub(super) fn with_revival(mut self, source: String, launch: RevivalSpec) -> Self {
        self.revival = Some((source, launch));
        self
    }

    pub(super) fn with_parent_model(
        mut self,
        model: Option<crate::tools::ToolModelSelection>,
    ) -> Self {
        self.parent_model = model;
        self
    }

    pub(super) fn with_cost_budget(mut self, budget: Option<crate::cost::CostBudget>) -> Self {
        self.cost_budget = budget;
        self
    }

    pub(super) fn with_workspace_roots(
        mut self,
        roots: Option<super::workspace::CapturedRoots>,
    ) -> Self {
        self.workspace_roots = roots;
        self
    }

    pub(super) fn with_worker_model_selection(
        mut self,
        model: Option<super::model_selection::Selection>,
    ) -> Self {
        self.worker_model_selection = model;
        self
    }

    pub(super) fn with_worker_fallback_policy(mut self, policy: String) -> Self {
        self.worker_fallback_policy = Some(policy);
        self
    }

    pub(super) fn with_worker_isolation(
        mut self,
        capture: Option<Arc<super::worker::isolation::Capture>>,
    ) -> Self {
        self.worker_isolation = capture;
        self
    }

    /// Parallel execution never mutates the parent through isolated writeback.
    /// Every source checkout is captured before launch, including tasks waiting
    /// for a concurrency slot. Accepted patches are installed only after all
    /// children finish, in authored task order. A pending attempt keeps its hub
    /// lease so cancellation can still reject it before application.
    pub(super) async fn run_parallel(
        &self,
        agents: &BTreeMap<String, AgentDefinition>,
        tasks: Vec<SubagentTask>,
        concurrency: usize,
        on_update: Option<UpdateCallback>,
    ) -> Vec<SubagentResult> {
        crate::agent_hub::with_registry(Arc::clone(&self.hub), async {
            let baselines = self.capture_baselines(agents, &tasks);
            let update = on_update.as_ref();
            let mut completed = stream::iter(tasks.into_iter().zip(baselines).enumerate())
                .map(|(index, (task, baseline))| async move {
                    (
                        index,
                        self.run_pending(agents, task, None, update, baseline.as_ref())
                            .await,
                    )
                })
                .buffer_unordered(concurrency)
                .collect::<Vec<_>>()
                .await;
            completed.sort_by_key(|(index, _)| *index);
            let mut results = Vec::with_capacity(completed.len());
            for (_, pending) in completed {
                results.push(self.public_result(pending.finish(update).await));
            }
            results
        })
        .await
    }

    fn task_cwd(&self, task: &SubagentTask) -> PathBuf {
        task.cwd.as_ref().map_or_else(
            || self.cwd.clone(),
            |path| {
                if path.is_absolute() {
                    path.clone()
                } else {
                    self.cwd.join(path)
                }
            },
        )
    }

    /// Invalid or unauthorized tasks must not cause snapshot I/O. Preparation
    /// failures stay attached to their task; unrelated repositories can run.
    /// Reusing a captured failure also avoids quietly giving a later sibling a
    /// different baseline after the source changes during preparation.
    fn capture_baselines(
        &self,
        agents: &BTreeMap<String, AgentDefinition>,
        tasks: &[SubagentTask],
    ) -> Vec<Option<BaselineCapture>> {
        let owner = AgentCx::for_current_or_request();
        let capabilities = owner.capabilities();
        if !capabilities.io || !capabilities.spawn || !capabilities.time {
            return vec![None; tasks.len()];
        }
        let mut roots = BTreeMap::<PathBuf, Result<Arc<IsoBaseline>, String>>::new();
        tasks
            .iter()
            .map(|task| {
                let agent = agents.get(&task.agent)?;
                if !isolation_policy(task).ok()?.0
                    || owner.checkpoint().is_err()
                    || self.deadline.check().is_err()
                {
                    return None;
                }
                let schema = task.output_schema.as_ref().or(agent.output_schema.as_ref());
                if schema.is_some_and(|schema| compile_output_schema(schema).is_err()) {
                    return None;
                }
                let cwd = self.task_cwd(task);
                if !cwd.is_dir() {
                    return Some(Err(format!(
                        "PI_ISO_CWD: working directory does not exist: {}",
                        cwd.display()
                    )));
                }
                let root = match crate::worktree_iso::isolation_root(&cwd) {
                    Ok(root) => root,
                    Err(error) => return Some(Err(error.to_string())),
                };
                let relative_cwd =
                    match crate::worktree_iso::relative_working_directory(&root, &cwd) {
                        Ok(relative) => relative,
                        Err(error) => return Some(Err(error.to_string())),
                    };
                if owner.checkpoint().is_err() || self.deadline.check().is_err() {
                    return None;
                }
                Some(
                    roots
                        .entry(root.clone())
                        .or_insert_with(|| {
                            IsoBaseline::capture(root)
                                .map(Arc::new)
                                .map_err(|error| error.to_string())
                        })
                        .clone()
                        .map(|workspace| TaskBaseline {
                            workspace,
                            relative_cwd,
                        }),
                )
            })
            .collect()
    }

    pub(super) async fn run_one(
        &self,
        agents: &BTreeMap<String, AgentDefinition>,
        task: SubagentTask,
        step: Option<usize>,
        on_update: Option<UpdateCallback>,
    ) -> SubagentResult {
        crate::agent_hub::with_registry(Arc::clone(&self.hub), async {
            let update = on_update.as_ref();
            let result = self
                .run_pending(agents, task, step, update, None)
                .await
                .finish(update)
                .await;
            self.public_result(result)
        })
        .await
    }

    /// At most one tool-free correction of the completed answer. The original
    /// attempt owns its effects, worktree and cancellation lease throughout;
    /// formatting never re-executes the assignment or creates another patch.
    #[allow(clippy::too_many_lines)] // Keep acceptance, retry and disposition together.
    async fn run_pending(
        &self,
        agents: &BTreeMap<String, AgentDefinition>,
        task: SubagentTask,
        step: Option<usize>,
        update: Option<&UpdateCallback>,
        baseline: Option<&BaselineCapture>,
    ) -> PendingRun {
        let Some(agent) = agents.get(&task.agent) else {
            return PendingRun::Settled(SubagentResult::unknown(task, step));
        };
        if let Err(error) = self.deadline.check() {
            return PendingRun::Settled(SubagentResult::failed(
                agent,
                task,
                step,
                error.to_string(),
            ));
        }
        let schema = task
            .output_schema
            .clone()
            .or_else(|| agent.output_schema.clone());
        if let Some(schema) = &schema
            && let Err(error) = compile_output_schema(schema)
        {
            return PendingRun::Settled(SubagentResult::failed(
                agent,
                task,
                step,
                format!("Invalid outputSchema: {error}"),
            ));
        }
        let owner = AgentCx::for_current_or_request();
        // Capture before execution spends the budget. A later explicit
        // revival must not inherit a zero budget from a timed-out settlement.
        // Preserve the authored task and launch policy for explicit revival;
        // schema correction never replaces it with the generated repair input.
        let launch = self.revival.as_ref().map_or_else(
            || RevivalSpec {
                agent: agent.clone(),
                task: task.clone(),
                step,
                cwd: self.cwd.clone(),
                global_dir: self.global_dir.clone(),
                child_binary: self.child_binary.clone(),
                role_model_spec: self.role_model_spec.clone(),
                parent_model: self.parent_model.clone(),
                timeout: self.deadline.remaining(),
                max_task_bytes: self.max_task_bytes,
                depth: child_depth(),
                public_task: self.public_task.clone(),
                launch_admission: self.launch_admission.clone(),
                cost_budget: self.cost_budget.clone(),
                workspace_roots: self.workspace_roots.clone(),
            },
            |(_, launch)| launch.clone(),
        );
        // Serial tasks also capture once before launch. Any schema correction
        // retains that original worktree, even if a callback or another writer
        // changes the parent directory after execution.
        let captured = if baseline.is_none() {
            self.capture_baselines(agents, std::slice::from_ref(&task))
                .pop()
                .flatten()
        } else {
            None
        };
        let baseline = baseline.or(captured.as_ref());
        let mut attempt = self
            .run_child_process(
                agent,
                task.clone(),
                step,
                update,
                schema.as_ref(),
                &owner,
                &launch,
                self.revival.as_ref().map(|(id, _)| id.as_str()),
                baseline,
                None,
            )
            .await;
        if attempt.result.is_error || schema.is_none() {
            return attempt.defer(owner, true, update).await;
        }
        let schema = schema.as_ref().expect("schema checked above");
        attempt.result.schema_retries = Some(0);
        match validate_child_output(&attempt.result.output, schema) {
            Ok(data) => {
                attempt.result.data = Some(data);
                attempt.result.schema_valid = Some(true);
                return attempt.defer(owner, true, update).await;
            }
            Err(errors) => {
                attempt.result.schema_valid = Some(false);
                attempt.result.validation_errors = Some(errors);
            }
        }

        let errors = attempt.result.validation_errors.clone().unwrap_or_default();
        // Keep the original lease and worktree live while the returned data is
        // repaired. This progress boundary remains cancellable and does not
        // announce a terminal hub result or apply any original edits.
        let original = attempt.result.clone();
        attempt.result.status = SubagentStatus::Running;
        emit_progress(update, &attempt.result);
        if !attempt.check(&owner) {
            return attempt.defer(owner, false, update).await;
        }
        let corrective_task =
            match corrective_retry_task(&original.output, &errors, self.max_task_bytes) {
                Ok(task) => task,
                Err(error) => {
                    attempt.result.fail(error.to_string());
                    return attempt.defer(owner, false, update).await;
                }
            };
        let corrective = SubagentTask {
            task: corrective_task,
            task_file: None,
            task_file_sha256: None,
            cwd: Some(original.cwd.clone()),
            isolation: None,
            iso_apply: None,
            ..task.clone()
        };
        let mut retry = self
            .run_child_process(
                agent,
                corrective,
                step,
                update,
                Some(schema),
                &owner,
                &launch,
                None,
                None,
                Some((attempt, schema)),
            )
            .await;
        // The repair process contributes only an answer. Metadata, file-input
        // identity, execution policy and the owned patch remain the original
        // attempt's, including the native revival policy held by its hub lease.
        let repaired = std::mem::replace(&mut retry.result, original);
        retry.result.schema_retries = Some(1);
        if repaired.is_error {
            retry.result.status = repaired.status;
            retry.result.is_error = true;
            retry.result.error = Some(format!(
                "Schema-only correction failed: {}",
                repaired
                    .error
                    .as_deref()
                    .unwrap_or("child execution failed")
            ));
            append_bounded_line(&mut retry.result.stderr, &repaired.stderr);
            return retry.defer(owner, false, update).await;
        }
        retry.result.output = repaired.output;
        match validate_child_output(&retry.result.output, schema) {
            Ok(data) => {
                retry.result.data = Some(data);
                retry.result.schema_valid = Some(true);
                retry.result.validation_errors = None;
            }
            Err(errors) => {
                retry.result.schema_valid = Some(false);
                retry.result.validation_errors = Some(errors);
                if task.schema_mode == SchemaMode::Strict {
                    retry.result.fail("Child output failed schema validation after the corrective retry (schemaMode: strict).".to_string());
                }
            }
        }
        // Permissive mode permits returning an invalid answer with a warning,
        // not installing edits that failed the requested acceptance contract.
        let accepted = retry.result.schema_valid == Some(true);
        retry.defer(owner, accepted, update).await
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    async fn run_child_process(
        &self,
        agent: &AgentDefinition,
        task: SubagentTask,
        step: Option<usize>,
        update: Option<&UpdateCallback>,
        schema: Option<&Value>,
        owner: &AgentCx,
        launch: &RevivalSpec,
        revived_from: Option<&str>,
        baseline: Option<&BaselineCapture>,
        correction: Option<(Attempt, &Value)>,
    ) -> Attempt {
        let correcting = correction.is_some();
        let cwd = self.task_cwd(&task);
        let args = correction.as_ref().map_or_else(
            || {
                child_args(
                    agent,
                    self.role_model_spec.as_deref(),
                    launch.parent_model.as_ref(),
                    task.model_selection.as_ref(),
                    schema,
                )
            },
            |(_, schema)| {
                super::schema_correction_args(
                    agent,
                    self.role_model_spec.as_deref(),
                    launch.parent_model.as_ref(),
                    task.model_selection.as_ref(),
                    schema,
                )
            },
        );
        // Every assignment uses the same private regular-file transport.
        // Inline instructions, predecessor output and corrective retries can
        // exceed argv limits just as captured taskFile instructions can.
        let stdin = if task.task.len() > self.max_task_bytes {
            Err(crate::error::Error::tool(
                "subagent",
                format!(
                    "PI_SUBAGENT_TASK_LIMIT: delegation instructions exceed {} bytes",
                    self.max_task_bytes
                ),
            ))
        } else {
            super::task_file::stdin(&task.task, owner, self.deadline)
        };
        let mut args = super::with_fallback_policy_args(args, task.fallback_policy.as_deref());
        let policy = isolation_policy(&task);
        let mut result =
            SubagentResult::starting(agent, task, step, &self.child_binary, &cwd, &args);
        let mut attempt = if let Some((mut original, _)) = correction {
            result.hub_id = original.result.hub_id.clone();
            result.tools.clear();
            original.result = result;
            original
        } else {
            Attempt::new(result, self.deadline)
        };
        attempt.result.task = launch.display_task().to_string();
        let stdin = match stdin {
            Ok(stdin) => stdin,
            Err(error) => {
                attempt.result.fail(error.to_string());
                return attempt;
            }
        };
        if !attempt.check(owner) {
            return attempt;
        }
        if let Some(budget) = &launch.cost_budget
            && let Err(error) = budget.admit()
        {
            attempt.result.fail(error.to_string());
            return attempt;
        }
        let capabilities = owner.capabilities();
        if !capabilities.io || !capabilities.spawn || !capabilities.time {
            attempt.result.fail(
                "PI_SUBAGENT_PERMISSION: child execution requires I/O, spawn and timer capabilities"
                    .to_string(),
            );
            return attempt;
        }
        let (isolated, mode) = match policy {
            Ok(policy) => policy,
            Err(error) => {
                attempt.result.fail(error);
                return attempt;
            }
        };
        // Isolated tasks use the captured directory, which may no longer exist
        // in the live parent after a queued sibling has run.
        if !isolated && !cwd.is_dir() {
            attempt.result.fail(format!(
                "Working directory does not exist: {}",
                cwd.display()
            ));
            return attempt;
        }
        // Tracking is a launch prerequisite, not optional telemetry. A failed
        // registration must never leave an unsteerable/uncontrollable child.
        let hub_entry = if correcting {
            let Some(entry) = attempt.hub.correction_entry(&mut attempt.result) else {
                return attempt;
            };
            entry
        } else {
            match attempt.hub.register(
                &agent.name,
                &launch.task.task,
                self.hub_kind,
                launch.clone(),
                revived_from,
            ) {
                Ok(entry) => entry,
                Err(error) => {
                    attempt.result.fail(error.to_string());
                    return attempt;
                }
            }
        };
        attempt.result.hub_id = Some(hub_entry.id.clone());
        if self.foreground && !correcting {
            let hold = self
                .hub
                .lock()
                .map_err(|_| {
                    crate::error::Error::tool("subagent", "PI_SUBAGENT_HUB: registry is poisoned")
                })
                .and_then(|mut hub| {
                    hub.hold_child_result(&hub_entry.id, self.deadline.remaining())
                });
            match hold {
                Ok(hold) => attempt.parent_wait = Some(hold),
                Err(error) => {
                    attempt.result.fail(error.to_string());
                    return attempt;
                }
            }
        }
        emit_progress(update, &attempt.result);
        if !attempt.check(owner) {
            return attempt;
        }
        if isolated && !correcting {
            let baseline = match baseline {
                Some(Ok(baseline)) => baseline,
                Some(Err(error)) => {
                    attempt.result.fail(error.clone());
                    return attempt;
                }
                None => {
                    attempt.result.fail(
                        "PI_ISO_CWD: isolated task has no captured launch directory".to_string(),
                    );
                    return attempt;
                }
            };
            match baseline.workspace.isolate(&attempt.result.task) {
                Ok(handle) => {
                    let working_directory = handle.working_directory(&baseline.relative_cwd);
                    // Retain the checkout even when its requested directory is
                    // missing. The rejected task must never launch at its root.
                    attempt.isolation = Some((handle, mode));
                    match working_directory {
                        Ok(cwd) => attempt.result.cwd = cwd,
                        Err(error) => {
                            attempt.result.fail(error.to_string());
                            return attempt;
                        }
                    }
                }
                Err(error) => {
                    attempt.result.fail(error.to_string());
                    return attempt;
                }
            }
        }
        if !attempt.check(owner) {
            return attempt;
        }
        // Only concrete paths in this captured worktree may be granted. The
        // private transport outlives the child, including cancellation cleanup.
        let workspace_transport = match launch
            .workspace_roots
            .as_ref()
            .filter(|_| !correcting)
            .map(|roots| {
                roots.prepare(
                    attempt.isolation.as_ref().map(|(handle, _)| handle),
                    owner,
                    self.deadline,
                )
            })
            .transpose()
        {
            Ok(transport) => transport,
            Err(error) => {
                attempt.result.fail(error.to_string());
                return attempt;
            }
        };
        if let Some(transport) = &workspace_transport {
            attempt.workspace_roots = Some(transport.lease.clone());
            attempt.result.workspace_roots = Some(transport.metadata.clone());
            if let Err(error) = transport.append_prompt(&mut args) {
                attempt.result.fail(error.to_string());
                return attempt;
            }
        }
        let _prompt_snapshot =
            match super::task_file::snapshot_prompt(&mut args, owner, self.deadline) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    attempt.result.fail(error.to_string());
                    return attempt;
                }
            };
        if let Some(transport) = &workspace_transport
            && let Err(error) = transport.append_args(&mut args)
        {
            attempt.result.fail(error.to_string());
            return attempt;
        }
        if !attempt.check(owner) {
            return attempt;
        }
        let messaging = !correcting && attempt.result.tools.iter().any(|tool| tool == "hub");
        let hub_channel = if messaging || launch.cost_budget.is_some() {
            match crate::agent_hub::ipc::ChildChannel::bind(
                &hub_entry.id,
                owner,
                self.deadline.remaining(),
            ) {
                Ok(channel) => {
                    Some(channel.with_cost_budget(launch.cost_budget.clone(), messaging))
                }
                Err(error) => {
                    attempt.result.fail(error.to_string());
                    return attempt;
                }
            }
        } else {
            None
        };
        let mut command = Command::new(&self.child_binary);
        crate::agent_hub::ipc::ChildChannel::configure_child(&mut command, hub_channel.as_ref());
        if let Err(error) = self.deadline.configure_child(&mut command) {
            attempt.result.fail(error.to_string());
            return attempt;
        }
        command
            .args(&args)
            .current_dir(&attempt.result.cwd)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("PI_CODING_AGENT_DIR", &self.global_dir)
            .env("PI_SUBAGENT_PARENT_PID", std::process::id().to_string())
            .env(
                "PI_SUBAGENT_DEPTH",
                launch.depth.max(child_depth()).to_string(),
            )
            .env("PI_SUBAGENT_RUN_ID", &hub_entry.id);
        if correcting {
            // Queued task steering belongs to the original execution, never
            // to a pass that is permitted only to repair returned JSON data.
            command.env_remove("PI_SUBAGENT_STEER_FILE");
        } else {
            command.env("PI_SUBAGENT_STEER_FILE", &hub_entry.steer_path);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
        }
        #[cfg(windows)]
        let mut pipes = match pipes::ChildPipes::configure(&mut command) {
            Ok(pipes) => pipes,
            Err(error) => {
                attempt
                    .result
                    .fail(format!("PI_SUBAGENT_PIPE_SETUP: {error}"));
                return attempt;
            }
        };
        // Check after callbacks and setup, immediately before dispatch.
        if !attempt.check(owner) {
            return attempt;
        }
        // Scope can change during host progress callbacks. Retain this policy
        // on the private launch so schema retries and revival check it too.
        if launch.launch_admission.is_some() {
            if let Err(error) = launch.check_launch_admission() {
                attempt.result.fail(error.to_string());
                return attempt;
            }
            if !attempt.check(owner) {
                return attempt;
            }
        }
        let mut child = match ChildProcessGuard::spawn(owner, &mut command) {
            // Bind process authority before activation. The same guard then
            // serializes reaping and retirement even when this future drops.
            Ok(child) => child
                .with_process_lifetime(attempt.hub.process_lifetime())
                .with_hub_channel(hub_channel),
            Err(error) => {
                attempt.result.fail(format!(
                    "Failed to launch {}: {error}",
                    self.child_binary.display()
                ));
                return attempt;
            }
        };
        // Configured Windows Stdio retains parent writer copies in Command.
        // Close them now so only the child tree can keep output alive.
        drop(command);
        attempt.result.pid = Some(child.id());
        // Close the registration-to-spawn race. A kill observed after OS spawn
        // still owns a reaper and must not be announced as a new running task.
        if !attempt.check(owner) {
            return attempt;
        }
        let activated = if correcting {
            attempt
                .hub
                .mark_correction_running(child.id(), &mut attempt.result)
        } else {
            attempt.hub.mark_running(child.id(), &mut attempt.result)
        };
        if !activated {
            return attempt;
        }
        emit_progress(update, &attempt.result);
        #[cfg(not(windows))]
        let Some(stdout) = child.child.as_mut().and_then(|child| child.stdout.take()) else {
            attempt
                .result
                .fail("Child stdout was not piped.".to_string());
            return attempt;
        };
        #[cfg(not(windows))]
        let Some(stderr) = child.child.as_mut().and_then(|child| child.stderr.take()) else {
            attempt
                .result
                .fail("Child stderr was not piped.".to_string());
            return attempt;
        };
        // Unix descriptors and Windows overlapped readers belong to this
        // future. No per-child reader thread survives a dropped turn or a
        // writer retained outside the owned child tree.
        #[cfg(unix)]
        let mut pipes = match pipes::ChildPipes::new(stdout, stderr) {
            Ok(pipes) => pipes,
            Err(error) => {
                attempt
                    .result
                    .fail(format!("PI_SUBAGENT_PIPE_SETUP: {error}"));
                return attempt;
            }
        };
        #[cfg(not(any(unix, windows)))]
        let (rx, stdout, stderr) = {
            let (tx, rx) = mpsc::sync_channel(protocol::PIPE_QUEUE_CAPACITY);
            let stdout = spawn_pipe_reader(stdout, PipeKind::Stdout, tx.clone());
            let stderr = spawn_pipe_reader(stderr, PipeKind::Stderr, tx);
            (rx, stdout, stderr)
        };
        let mut protocol = protocol::ChildProtocol::default();
        loop {
            if !attempt.check(owner) {
                child.terminate();
                break;
            }
            // Bounded nonblocking work keeps messaging inside the process
            // lifetime and leaves every tick a cancellation checkpoint.
            child.poll_hub();
            #[cfg(any(unix, windows))]
            pipes.drain(&mut protocol, &mut attempt.result, update);
            #[cfg(not(any(unix, windows)))]
            drain_child_frames(&rx, &mut protocol, &mut attempt.result, update);
            if !attempt.check(owner) {
                // Invalid frames and expired budgets must stop the producer,
                // including one that continues writing after agent_end.
                child.terminate();
                break;
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    attempt.result.exit_code = status.code();
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    attempt
                        .result
                        .fail(format!("Failed while waiting for child: {error}"));
                    child.terminate();
                    break;
                }
            }
            poll_pause(owner).await;
        }
        // No descendant should keep writing or hold the pipes open after its
        // root exits. Cleanup gets a separate bounded drain, not a new work budget.
        child.stop_descendants();
        #[cfg(any(unix, windows))]
        pipes
            .finish(
                &mut protocol,
                &mut attempt.result,
                update,
                owner,
                self.deadline,
            )
            .await;
        #[cfg(not(any(unix, windows)))]
        drain_until_reader_exit(
            rx,
            &mut protocol,
            &mut attempt.result,
            update,
            stdout,
            stderr,
            owner,
            self.deadline,
        )
        .await;
        if attempt.check(owner) {
            if attempt.result.exit_code != Some(0) {
                attempt.result.fail(format!(
                    "Child exited with code {}.",
                    attempt.result.exit_code.unwrap_or(-1)
                ));
            } else if let Err(error) = protocol.finish() {
                attempt.result.fail(error.to_string());
            } else {
                attempt.result.status = SubagentStatus::Completed;
            }
        }
        child.disarm();
        attempt
    }
}

fn isolation_policy(task: &SubagentTask) -> Result<(bool, IsoApplyMode), String> {
    let isolated = match task
        .isolation
        .as_deref()
        .unwrap_or("none")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "none" => false,
        "worktree" => true,
        _ => return Err("PI_SUBAGENT_ISOLATION: isolation must be none or worktree".to_string()),
    };
    let mode = IsoApplyMode::parse(task.iso_apply.as_deref()).map_err(|error| error.to_string())?;
    Ok((isolated, mode))
}

fn cancel(result: &mut SubagentResult, message: &str) {
    result.status = SubagentStatus::Cancelled;
    result.error = Some(message.to_string());
    result.is_error = true;
}

/// Preserve an existing failure, and distinguish an execution timeout from a
/// user's cancellation. Neither authorizes accepting or applying partial work.
fn check_budget(owner: &AgentCx, deadline: Deadline, result: &mut SubagentResult) -> bool {
    if owner.checkpoint().is_err() {
        cancel(result, CANCELLED);
        return false;
    }
    if !ownership::checkpoint(result) {
        return false;
    }
    if !result.is_error
        && let Err(error) = deadline.check()
    {
        result.fail(error.to_string());
    }
    !result.is_error
}

fn check_workspace_roots(
    roots: Option<&super::workspace::CapturedRoots>,
    result: &mut SubagentResult,
) -> bool {
    if let Some(roots) = roots
        && let Err(error) = roots.check()
    {
        result.fail(error.to_string());
        return false;
    }
    true
}

#[allow(clippy::large_enum_variant)]
enum PendingRun {
    Settled(SubagentResult),
    AwaitingWriteback {
        attempt: Attempt,
        accepted: bool,
        owner: AgentCx,
    },
}

impl PendingRun {
    async fn finish(self, update: Option<&UpdateCallback>) -> SubagentResult {
        match self {
            Self::Settled(result) => result,
            Self::AwaitingWriteback {
                attempt,
                accepted,
                owner,
            } => attempt.finish(&owner, accepted, update).await,
        }
    }
}

struct Attempt {
    result: SubagentResult,
    isolation: Option<(IsoHandle, IsoApplyMode)>,
    hub: HubLease,
    deadline: Deadline,
    parent_wait: Option<Arc<crate::agent_hub::DependencyHold>>,
    workspace_roots: Option<super::workspace::CapturedRoots>,
}

impl Attempt {
    fn new(result: SubagentResult, deadline: Deadline) -> Self {
        Self {
            result,
            isolation: None,
            hub: HubLease::empty(),
            deadline,
            parent_wait: None,
            workspace_roots: None,
        }
    }

    fn check(&mut self, owner: &AgentCx) -> bool {
        check_budget(owner, self.deadline, &mut self.result)
            && check_workspace_roots(self.workspace_roots.as_ref(), &mut self.result)
    }

    async fn defer(
        self,
        owner: AgentCx,
        accepted: bool,
        update: Option<&UpdateCallback>,
    ) -> PendingRun {
        if accepted
            && !self.result.is_error
            && matches!(self.result.status, SubagentStatus::Completed)
            && matches!(self.isolation.as_ref(), Some((_, IsoApplyMode::Apply)))
        {
            // Keep ownership until ordered writeback. Dropping this value
            // cancels its hub lease and leaves the worktree inspectable.
            PendingRun::AwaitingWriteback {
                attempt: self,
                accepted,
                owner,
            }
        } else {
            // Non-isolated work and explicit keep/drop do not mutate the
            // parent. Preserve their immediate completion and retry behavior.
            PendingRun::Settled(self.finish(&owner, accepted, update).await)
        }
    }

    async fn finish(
        mut self,
        owner: &AgentCx,
        accepted: bool,
        update: Option<&UpdateCallback>,
    ) -> SubagentResult {
        self.check(owner);
        let accepted = accepted
            && !self.result.is_error
            && matches!(self.result.status, SubagentStatus::Completed);
        if let Some((handle, requested)) = self.isolation.take() {
            // Both apply and explicit drop require an accepted result. A
            // failure keeps the evidence; no failed attempt is auto-deleted.
            let mode = if accepted {
                requested
            } else {
                IsoApplyMode::Keep
            };
            let mut outcome = IsoOutcome {
                schema: crate::worktree_iso::ISO_SCHEMA.to_string(),
                worktree_path: handle.path.display().to_string(),
                branch: handle.branch.clone(),
                diff_stat: String::new(),
                patch: String::new(),
                conflicted_files: Vec::new(),
                apply_mode: mode.as_str().to_string(),
                applied: false,
            };
            match crate::worktree_iso::collect_diff(&handle) {
                Ok((patch, stat)) => {
                    outcome.patch = patch;
                    outcome.diff_stat = stat;
                    // Recheck after snapshot collection, immediately before
                    // mutation dispatch. Once apply begins it is not rolled
                    // back or misreported merely because the clock advances.
                    let in_budget = self.check(owner);
                    if !in_budget {
                        outcome.apply_mode = "keep".to_string();
                    } else if mode == IsoApplyMode::Apply {
                        let workspace_roots = self.workspace_roots.clone();
                        let applied = crate::worktree_iso::apply_to_parent_owned(
                            &handle,
                            &outcome.patch,
                            owner,
                            || {
                                check_budget(owner, self.deadline, &mut self.result)
                                    && check_workspace_roots(
                                        workspace_roots.as_ref(),
                                        &mut self.result,
                                    )
                            },
                        )
                        .await;
                        match applied {
                            Ok(true) => {
                                outcome.applied = true;
                                if let Err(error) = crate::worktree_iso::drop_worktree(&handle) {
                                    self.result.fail(format!("Edits were applied, but isolated worktree cleanup failed: {error}"));
                                }
                            }
                            Ok(false) => {
                                // The checkpoint already records the actual
                                // cancellation, timeout or lost hub authority.
                                // Preserve it and the unapplied worktree.
                                outcome.apply_mode = "keep".to_string();
                            }
                            Err(error) => {
                                outcome.conflicted_files =
                                    error.to_string().lines().map(str::to_string).collect();
                                self.result.fail(error.to_string());
                            }
                        }
                    } else if mode == IsoApplyMode::Drop
                        && let Err(error) = crate::worktree_iso::drop_worktree(&handle)
                    {
                        self.result
                            .fail(format!("Isolated worktree cleanup failed: {error}"));
                    }
                }
                Err(error) => {
                    outcome.apply_mode = "keep".to_string();
                    if !self.result.is_error {
                        self.result.fail(format!(
                            "Failed to collect isolated diff; worktree preserved: {error}"
                        ));
                    }
                }
            }
            self.result.iso = Some(outcome);
        }
        self.hub.settle(&self.result);
        drop(self.parent_wait.take());
        emit_progress(update, &self.result);
        self.result
    }
}

struct ChildProcessGuard {
    child: Option<std::process::Child>,
    root_reaped: bool,
    descendants_stopped: bool,
    process_lease: Option<ProcessLease>,
    hub_channel: Option<crate::agent_hub::ipc::ChildChannel>,
}

impl ChildProcessGuard {
    fn spawn(owner: &AgentCx, command: &mut Command) -> std::io::Result<Self> {
        // Capability-checked dispatch establishes Windows Job membership
        // before the child can run. Retain its reaper immediately, without a
        // second attachment that would close the Job already owning the tree.
        let child = owner.process().spawn_checked(command)?;
        Ok(Self::new(child))
    }
    const fn new(child: std::process::Child) -> Self {
        Self {
            child: Some(child),
            root_reaped: false,
            descendants_stopped: false,
            process_lease: None,
            hub_channel: None,
        }
    }
    fn with_process_lifetime(mut self, lease: ProcessLease) -> Self {
        self.process_lease = Some(lease);
        self
    }
    fn with_hub_channel(mut self, channel: Option<crate::agent_hub::ipc::ChildChannel>) -> Self {
        self.hub_channel = channel;
        self
    }
    fn poll_hub(&mut self) {
        if let Some(channel) = self.hub_channel.as_mut() {
            channel.poll();
        }
    }
    fn id(&self) -> u32 {
        self.child.as_ref().map_or(0, std::process::Child::id)
    }
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let child = self.child.as_mut().expect("owned child");
        let status = if let Some(lease) = &self.process_lease {
            lease.try_wait(child)
        } else {
            child.try_wait()
        };
        if matches!(&status, Ok(Some(_))) {
            self.root_reaped = true;
            // No listener or credential survives OS reaping, including while
            // output acceptance or ordered writeback remains pending.
            self.hub_channel = None;
        }
        status
    }
    fn stop_descendants(&mut self) {
        if self.descendants_stopped {
            return;
        }
        self.descendants_stopped = true;
        let pid = self.id();
        if pid == 0 {
            return;
        }
        if !self.root_reaped {
            // Native Bash jobs form their own process groups. Snapshot those
            // descendants while this unreaped root still reserves its PID,
            // before killing the root can orphan them. After successful reaping
            // only the original group's cleanup remains valid; a tree walk by
            // numeric PID could otherwise target a newly reused process ID.
            crate::tools::kill_process_group_tree(Some(pid));
            return;
        }
        #[cfg(unix)]
        if let Ok(pid) = i32::try_from(pid)
            && let Some(group) = rustix::process::Pid::from_raw(pid)
        {
            // This group was created by CommandExt::process_group(0).
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        #[cfg(not(unix))]
        crate::tools::kill_process_tree(Some(pid));
    }
    fn terminate(&mut self) {
        // Revoke peer authority before any blocking termination or reaping.
        self.hub_channel = None;
        if let Some(lease) = self.process_lease.take() {
            // The lease holds the hub lock while terminating and retiring the
            // PID. A separate destructor would leave a reused PID signalable
            // between child.wait() and retirement when a future is dropped.
            lease.terminate(self);
        } else {
            self.terminate_untracked();
        }
    }
    fn terminate_untracked(&mut self) {
        self.stop_descendants();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    fn disarm(&mut self) {
        self.hub_channel = None;
        let _ = self.child.take();
    }
}

impl Drop for ChildProcessGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Clone, Copy)]
enum PipeKind {
    Stdout,
    Stderr,
}

enum PipeFrame {
    Data(PipeKind, String),
    Error(&'static str),
}

#[cfg(not(any(unix, windows)))]
fn spawn_pipe_reader<R: Read + Send + 'static>(
    pipe: R,
    kind: PipeKind,
    sender: mpsc::SyncSender<PipeFrame>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        loop {
            let bytes = match protocol::read_frame(&mut reader) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => break,
                Err(error) => {
                    let _ = sender.send(PipeFrame::Error(error));
                    break;
                }
            };
            let line = match kind {
                PipeKind::Stderr => String::from_utf8_lossy(&bytes).into_owned(),
                PipeKind::Stdout => {
                    let Ok(line) = String::from_utf8(bytes) else {
                        let _ = sender.send(PipeFrame::Error(
                            "PI_SUBAGENT_PROTOCOL: child stdout is not UTF-8",
                        ));
                        break;
                    };
                    line
                }
            };
            if sender.send(PipeFrame::Data(kind, line)).is_err() {
                break;
            }
        }
    })
}

#[cfg(any(not(any(unix, windows)), test))]
fn drain_child_frames(
    receiver: &Receiver<PipeFrame>,
    protocol: &mut protocol::ChildProtocol,
    result: &mut SubagentResult,
    update: Option<&UpdateCallback>,
) {
    // A continuously producing child cannot starve cancellation or exit checks.
    for _ in 0..DRAIN_BATCH {
        let Ok(frame) = receiver.try_recv() else {
            break;
        };
        apply_child_frame(frame, protocol, result, update);
    }
}

/// One protocol acceptance path for both transports. In particular, a final
/// answer never turns subsequent malformed stdout into an ignored diagnostic.
fn apply_child_frame(
    frame: PipeFrame,
    protocol: &mut protocol::ChildProtocol,
    result: &mut SubagentResult,
    update: Option<&UpdateCallback>,
) {
    match frame {
        PipeFrame::Error(error) if !result.is_error => result.fail(error.to_string()),
        PipeFrame::Data(PipeKind::Stderr, line) => {
            append_bounded_line(&mut result.stderr, &line);
        }
        PipeFrame::Data(PipeKind::Stdout, line)
            if !result.is_error && ownership::checkpoint(result) =>
        {
            match protocol.ingest(&line, &mut result.output) {
                Ok(changed) => {
                    let hub = crate::agent_hub::current_registry();
                    if let Some(id) = &result.hub_id
                        && let Ok(mut registry) = hub.lock()
                    {
                        registry.append_transcript(id, &line);
                    }
                    if changed {
                        emit_progress(update, result);
                    }
                }
                Err(error) => result.fail(error.to_string()),
            }
        }
        _ => {}
    }
}

async fn poll_pause(owner: &AgentCx) {
    owner.time().sleep(Duration::from_millis(10)).await;
}

#[cfg(any(not(any(unix, windows)), test))]
#[allow(clippy::too_many_arguments)]
async fn drain_until_reader_exit(
    receiver: Receiver<PipeFrame>,
    protocol: &mut protocol::ChildProtocol,
    result: &mut SubagentResult,
    update: Option<&UpdateCallback>,
    stdout: JoinHandle<()>,
    stderr: JoinHandle<()>,
    owner: &AgentCx,
    work_deadline: Deadline,
) {
    let deadline = Instant::now() + PIPE_DRAIN_TIMEOUT;
    loop {
        check_budget(owner, work_deadline, result);
        drain_child_frames(&receiver, protocol, result, update);
        if stdout.is_finished() && stderr.is_finished() {
            // Neither thread can produce another frame after this barrier.
            // There can still be a full queue, not merely one drain batch.
            for _ in 0..protocol::PIPE_QUEUE_CAPACITY.div_ceil(DRAIN_BATCH) {
                check_budget(owner, work_deadline, result);
                drain_child_frames(&receiver, protocol, result, update);
            }
            let stdout_ok = stdout.join().is_ok();
            let stderr_ok = stderr.join().is_ok();
            if (!stdout_ok || !stderr_ok) && !result.is_error {
                result.fail(protocol::PIPE_ERROR.to_string());
            }
            return;
        }
        if owner.checkpoint().is_err() {
            cancel(result, CANCELLED);
        }
        if Instant::now() >= deadline {
            if !result.is_error {
                result.fail(
                    "PI_SUBAGENT_PIPE_TIMEOUT: child pipes did not close after process termination"
                        .to_string(),
                );
            }
            return;
        }
        poll_pause(owner).await;
    }
}

#[cfg(all(test, windows))]
mod windows_process_tests {
    use super::*;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::Path;
    use win32job::{ExtendedLimitInfo, Job};

    const FIXTURE: &str = "subagents::execution::windows_process_tests::subagent_process_fixture";
    const ROLE_ENV: &str = "PI_TEST_SUBAGENT_PROCESS_ROLE";
    const DIRECTORY_ENV: &str = "PI_TEST_SUBAGENT_PROCESS_DIRECTORY";

    fn fixture_command(role: &str, directory: &Path) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", FIXTURE, "--nocapture"])
            .env(ROLE_ENV, role)
            .env(DIRECTORY_ENV, directory)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    #[test]
    fn subagent_process_fixture() {
        let Ok(role) = std::env::var(ROLE_ENV) else {
            return;
        };
        let directory = PathBuf::from(std::env::var_os(DIRECTORY_ENV).unwrap());
        if role == "descendant" {
            std::fs::write(directory.join("descendant.ready"), "ready").unwrap();
            std::thread::sleep(Duration::from_secs(30));
            return;
        }
        assert_eq!(role, "root");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !directory.join("start").exists() {
            assert!(
                Instant::now() < deadline,
                "parent did not start the fixture"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut descendant = fixture_command("descendant", &directory).spawn().unwrap();
        std::fs::write(
            directory.join("descendant.pid"),
            descendant.id().to_string(),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if directory.join("exit-root").exists() {
                // Deliberately leave a live descendant to exercise cleanup
                // after the root is reaped. The observer Job owns fallback
                // cleanup if the parent's assertion fails.
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = descendant.kill();
        let _ = descendant.wait();
    }

    struct Fixture {
        child: ChildProcessGuard,
        observer: Job,
        directory: tempfile::TempDir,
    }

    impl Fixture {
        fn start() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let owner = AgentCx::for_request();
            // This is the exact dispatch and ownership transfer used by
            // ChildRunner. Do not attach a Job after this call: doing so
            // would hide the regression in spawn_checked.
            let child =
                ChildProcessGuard::spawn(&owner, &mut fixture_command("root", directory.path()))
                    .unwrap();
            let mut limits = ExtendedLimitInfo::new();
            limits.limit_kill_on_job_close();
            let observer = Job::create_with_limit_info(&limits).unwrap();
            observer
                .assign_process(child.child.as_ref().unwrap().as_raw_handle() as isize)
                .unwrap();
            // This separate nested Job only observes liveness and provides
            // panic cleanup. It is never registered in Pi's Job registry.
            std::fs::write(directory.path().join("start"), "start").unwrap();
            let fixture = Self {
                child,
                observer,
                directory,
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            let descendant = loop {
                if fixture.directory.path().join("descendant.ready").exists()
                    && let Ok(text) =
                        std::fs::read_to_string(fixture.directory.path().join("descendant.pid"))
                    && let Ok(pid) = text.parse::<usize>()
                {
                    break pid;
                }
                assert!(Instant::now() < deadline, "descendant did not start");
                std::thread::sleep(Duration::from_millis(10));
            };
            let members = fixture.observer.query_process_id_list().unwrap();
            assert!(members.contains(&usize::try_from(fixture.child.id()).unwrap()));
            assert!(members.contains(&descendant));
            fixture
        }

        fn reap_root(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self
                .child
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .is_none()
            {
                assert!(Instant::now() < deadline, "subagent root did not exit");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn assert_tree_stopped(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !self.observer.query_process_id_list().unwrap().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "subagent descendants survived cleanup"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn checked_dispatch_returns_a_subagent_tree_already_owned_by_its_job() {
        let mut fixture = Fixture::start();
        // Use registry-only termination before invoking the guard's fallback
        // process walk. A raw spawn cannot pass by killing the same PIDs later.
        crate::tools::terminate_reaped_child_discipline(fixture.child.id());
        fixture.reap_root();
        fixture.assert_tree_stopped();
        fixture.child.disarm();
    }

    #[test]
    fn subagent_guard_stops_the_tree_after_cancellation_and_natural_root_exit() {
        for root_exits in [false, true] {
            let mut fixture = Fixture::start();
            if root_exits {
                std::fs::write(fixture.directory.path().join("exit-root"), "exit").unwrap();
                fixture.reap_root();
                assert!(
                    !fixture.observer.query_process_id_list().unwrap().is_empty(),
                    "the fixture must leave a live descendant after root exit"
                );
                fixture.child.stop_descendants();
                fixture.child.disarm();
            } else {
                fixture.child.terminate();
            }
            fixture.assert_tree_stopped();
        }
    }
}

#[cfg(test)]
mod settled_queue_tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn drain_fixture(trailing_failure: bool) -> (SubagentResult, protocol::ChildProtocol) {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        let owner = AgentCx::from_cx(runtime.request_cx_with_budget(asupersync::Budget::new()));
        let deadline = Deadline::for_request(Some(Duration::from_secs(10)), None).unwrap();
        let agent = super::super::tan_agent_definition();
        let task: SubagentTask =
            serde_json::from_value(json!({"agent":"tan","task":"fixture"})).unwrap();
        let mut result =
            SubagentResult::starting(&agent, task, None, Path::new("pi"), Path::new("."), &[]);
        let mut protocol = protocol::ChildProtocol::default();
        let (sender, receiver) = mpsc::sync_channel(protocol::PIPE_QUEUE_CAPACITY);
        let completion = json!({"type":"agent_end","messages":[{
            "role":"assistant","stopReason":"stop","content":[{"type":"text","text":"final answer"}]
        }]})
        .to_string();
        for index in 0..protocol::PIPE_QUEUE_CAPACITY {
            let line = if index == 0 && trailing_failure {
                completion.clone()
            } else if index + 1 == protocol::PIPE_QUEUE_CAPACITY {
                if trailing_failure {
                    "not-json".to_string()
                } else {
                    completion.clone()
                }
            } else {
                json!({"type":"usage","tokens":index}).to_string()
            };
            sender
                .send(PipeFrame::Data(PipeKind::Stdout, line))
                .unwrap();
        }
        drop(sender);
        let stdout = thread::spawn(|| {});
        let stderr = thread::spawn(|| {});
        let wait_until = Instant::now() + Duration::from_secs(2);
        while !stdout.is_finished() || !stderr.is_finished() {
            assert!(
                Instant::now() < wait_until,
                "fixture readers did not settle"
            );
            thread::yield_now();
        }
        runtime.block_on(drain_until_reader_exit(
            receiver,
            &mut protocol,
            &mut result,
            None,
            stdout,
            stderr,
            &owner,
            deadline,
        ));
        (result, protocol)
    }

    #[test]
    fn settled_readers_do_not_drop_a_completion_behind_multiple_batches() {
        let (result, protocol) = drain_fixture(false);
        assert!(!result.is_error, "{:?}", result.error);
        assert_eq!(result.output, "final answer");
        assert!(protocol.finish().is_ok());
    }

    #[test]
    fn settled_readers_do_not_hide_a_failure_after_an_earlier_completion() {
        let (result, protocol) = drain_fixture(true);
        assert!(result.is_error);
        assert!(protocol.finish().is_err());
    }
}
