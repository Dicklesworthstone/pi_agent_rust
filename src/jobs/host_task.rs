//! Owned native work in the ordinary jobs registry. A task's future, privacy
//! projection and cancellation context all outlive the launching tool call;
//! no borrowed Agent, approval callback or eval host crosses this boundary.

use super::{
    ArtifactCleanupOutcome, ArtifactRetentionPolicy, ArtifactSink, CancelDeadline, ForegroundJob,
    JobDelivery, JobEntry, JobSnapshot, JobStatus, JobWaitHandle, MAX_ARTIFACT_BYTES,
    MAX_ARTIFACT_FILES, MAX_TOTAL_ARTIFACT_BYTES, MIN_RETAINED_ARTIFACT_FILES, OUTPUT_TAIL_BYTES,
    TailBuffer, acquire_artifact_budget_lock, capture_session_spawn_generation,
    create_job_artifact, enforce_artifact_retention, lifecycle_lock, now_ms, registry,
    reserve_job_slot, settle_job_and_enqueue_notice, settle_job_without_notice,
};
use crate::agent_cx::AgentCx;
use crate::error::{Error, Result};
use crate::model::{ContentBlock, TextContent};
use crate::text_completion::AuxiliaryPrivacySnapshot;
use crate::tools::ToolOutput;
use asupersync::sync::Notify;
use std::cell::RefCell;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) const TASK_SCHEMA: &str = "pi.host_job.v1";
const PROGRESS_SCHEMA: &str = "pi.host_job.progress.v1";
const INTERRUPTED_SCHEMA: &str = "pi.host_job.interrupted.v1";
const MAX_TASK_RESULT_BYTES: usize = 1024 * 1024;
const MAX_TASK_LABEL_BYTES: usize = 256;
const TASK_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Identity supplied by the owned-task runner, never by a model or a child.
#[derive(Clone, PartialEq, Eq)]
pub struct NativeTaskOwner {
    pub(crate) session: String,
    pub(crate) job: String,
}

thread_local! {
    static CURRENT_NATIVE_TASK: RefCell<Option<NativeTaskOwner>> = const { RefCell::new(None) };
}

pub fn current_native_task() -> Option<NativeTaskOwner> {
    CURRENT_NATIVE_TASK.with_borrow(Clone::clone)
}

struct NativeTaskScope {
    previous: Option<NativeTaskOwner>,
    // A scope cannot move to another thread with a different TLS slot.
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl NativeTaskScope {
    fn enter(owner: NativeTaskOwner) -> Self {
        Self {
            previous: CURRENT_NATIVE_TASK.replace(Some(owner)),
            _thread: std::marker::PhantomData,
        }
    }
}

impl Drop for NativeTaskScope {
    fn drop(&mut self) {
        CURRENT_NATIVE_TASK.set(self.previous.take());
    }
}

/// Retain the owner's shutdown generation across asynchronous preflight. A
/// caller must resolve its live session again after taking this token; if it
/// changed, dropping the token abandons admission without starting any work.
pub struct TaskAdmission(
    super::SessionSpawnAttempt,
    Option<Instant>,
    crate::agent_hub::SharedHub,
);

impl TaskAdmission {
    /// Freeze the original admission deadline before asynchronous preparation.
    /// Reapplying this bound can only shorten it; later launch or result polling
    /// never renews the task's budget.
    pub(crate) fn with_deadline(mut self, deadline: Instant) -> Self {
        self.1 = Some(self.1.map_or(deadline, |current| current.min(deadline)));
        self
    }
}

pub fn admit_owned_task(owner_session_id: &str) -> Result<TaskAdmission> {
    if owner_session_id.trim().is_empty() {
        return Err(Error::tool(
            "jobs",
            "PI_JOBS_SESSION_UNAVAILABLE: missing task owner",
        ));
    }
    // Check the retained parent before acquiring the jobs/lifecycle locks.
    // A live resolver switch must not admit a new-session job into an older
    // invocation's hub, even if it happened before the first identity read.
    let hub = crate::agent_hub::current_registry();
    let admitted = hub
        .lock()
        .map_err(|_| Error::tool("jobs", "PI_HUB_SESSION_UNAVAILABLE: parent hub is poisoned"))?
        .admits_native_owner(owner_session_id);
    if !admitted {
        return Err(Error::tool(
            "jobs",
            "PI_HUB_SESSION_CHANGED: native task owner differs from the captured parent session",
        ));
    }
    let admission = TaskAdmission(
        capture_session_spawn_generation(owner_session_id)?,
        None,
        hub,
    );
    #[cfg(test)]
    super::invoke_after_initial_owner_check_hook(owner_session_id);
    Ok(admission)
}

/// Commit a live native task's bounded progress and optional screened notice.
///
/// The jobs lock remains held through the callback and notice enqueue, so a
/// cancellation or session shutdown cannot interleave with accepting work or
/// publishing a completed turn. The callback must be synchronous and bounded:
/// it may acquire private task state, but must never await, enter any jobs API,
/// or dispatch provider/tool work. Callers must never enter this function while
/// holding that private state lock. Privacy projection and other expensive or
/// fallible preparation belong before this boundary; any returned notice must
/// already be screened. A rejected owner or stopped task never runs the callback.
#[allow(clippy::significant_drop_tightening)] // The lock covers both commit and notice.
pub fn with_owned_task_progress<T>(
    owner_session_id: &str,
    id: &str,
    commit: impl FnOnce() -> Result<(T, Option<String>)>,
) -> Result<T> {
    let stopped = || {
        Error::tool(
            "jobs",
            "PI_JOBS_TASK_STOPPED: native task is not accepting progress",
        )
    };
    let mut reg = registry().lock().map_err(|_| stopped())?;
    let live = reg.jobs.get(id).is_some_and(|job| {
        job.owner_session_id == owner_session_id
            && job.schema == TASK_SCHEMA
            && matches!(job.status, JobStatus::Running)
            && job.process_live
            && !job.cancel_requested
    });
    if !live || reg.shutting_down || reg.closing_owners.contains_key(owner_session_id) {
        return Err(stopped());
    }
    let (value, notice) = commit()?;
    if let Some(notice) = notice {
        let hub = reg.jobs.get(id).and_then(|job| job.hub_registry.clone());
        super::enqueue_owned_completion_notice(&mut reg, owner_session_id, &notice, hub);
    }
    Ok(value)
}

/// Replace an opted-in task's latest screened progress without writing another
/// artifact or completion notice. The caller must screen its complete typed
/// aggregate first; a second projection may not change any field. Preparation
/// stays outside the global jobs lock, then ownership and cancellation are
/// checked atomically with publication.
// Subagent, eval and test callers outside this module hand over the progress
// value by move.
#[allow(clippy::significant_drop_tightening, clippy::needless_pass_by_value)]
pub fn publish_owned_task_progress(
    owner_session_id: &str,
    id: &str,
    partial_result: ToolOutput,
    privacy: &AuxiliaryPrivacySnapshot,
) -> Result<()> {
    let prepared = (|| -> Result<(ToolOutput, usize)> {
        if partial_result.is_error {
            return Err(Error::tool(
                "jobs",
                "PI_JOBS_TASK_PROGRESS: progress cannot be a terminal error",
            ));
        }
        // Bound before converting a caller's structured result to a JSON value.
        let mut partial = BoundedJson(Vec::new());
        serde_json::to_writer(&mut partial, &partial_result).map_err(|_| {
            Error::tool("jobs", "PI_JOBS_TASK_RESULT_LIMIT: progress exceeds 1 MiB")
        })?;
        let partial: serde_json::Value = serde_json::from_slice(&partial.0)?;
        let output = ToolOutput {
            content: vec![ContentBlock::Text(TextContent::new(
                "Background task progress; work is still running.",
            ))],
            details: Some(serde_json::json!({"schema": PROGRESS_SCHEMA, "partialResult": partial})),
            is_error: false,
        };
        let output = protect_exact_result(&output, privacy)?;
        let mut encoded = BoundedJson(Vec::new());
        serde_json::to_writer(&mut encoded, &output).map_err(|_| {
            Error::tool("jobs", "PI_JOBS_TASK_RESULT_LIMIT: progress exceeds 1 MiB")
        })?;
        Ok((output, encoded.0.len()))
    })();
    let (output, result_bytes) = match prepared {
        Ok(value) => value,
        Err(error) => {
            // Cancellation can win the worker's terminal-state race. Withdraw
            // invalidated evidence synchronously so that race cannot preserve
            // a stale observation as an interrupted partial result.
            let _ = clear_owned_task_progress(owner_session_id, id);
            return Err(error);
        }
    };
    let stopped = || {
        Error::tool(
            "jobs",
            "PI_JOBS_TASK_STOPPED: native task is not accepting progress",
        )
    };
    let mut reg = registry().lock().map_err(|_| stopped())?;
    if reg.shutting_down || reg.closing_owners.contains_key(owner_session_id) {
        return Err(stopped());
    }
    let job = reg
        .jobs
        .get_mut(id)
        .filter(|job| {
            job.owner_session_id == owner_session_id
                && job.schema == TASK_SCHEMA
                && matches!(job.status, JobStatus::Running)
                && job.process_live
                && !job.cancel_requested
        })
        .ok_or_else(stopped)?;
    job.result = Some(output);
    job.result_bytes = result_bytes;
    super::prune_settled_jobs(&mut reg);
    Ok(())
}

/// Withdraw a previously published observation when later evidence fails the
/// task's privacy contract. Removal is permitted after cancellation or owner
/// shutdown starts, but never after the worker has fenced terminal publication.
#[allow(clippy::significant_drop_tightening)] // `job` borrows from the registry guard.
pub fn clear_owned_task_progress(owner_session_id: &str, id: &str) -> Result<()> {
    let stopped = || {
        Error::tool(
            "jobs",
            "PI_JOBS_TASK_STOPPED: native task cannot withdraw progress",
        )
    };
    let mut reg = registry().lock().map_err(|_| stopped())?;
    let job = reg
        .jobs
        .get_mut(id)
        .filter(|job| {
            job.owner_session_id == owner_session_id
                && job.schema == TASK_SCHEMA
                && matches!(job.status, JobStatus::Running)
                && job.process_live
        })
        .ok_or_else(stopped)?;
    if job
        .result
        .as_ref()
        .and_then(|result| result.details.as_ref())
        .is_some_and(|details| {
            details.get("schema").and_then(serde_json::Value::as_str) == Some(PROGRESS_SCHEMA)
        })
    {
        job.result = None;
        job.result_bytes = 0;
    }
    Ok(())
}

/// Exercise the shared launch engine from synchronous lifecycle fixtures.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn spawn_owned_task<F>(
    admission: TaskAdmission,
    label: &str,
    owner: AgentCx,
    timeout: Duration,
    artifact_root: Option<&Path>,
    privacy: AuxiliaryPrivacySnapshot,
    future: F,
) -> Result<JobSnapshot>
where
    F: Future<Output = Result<ToolOutput>> + Send + 'static,
{
    let work = OwnedWork {
        owner,
        hub: Arc::clone(&admission.2),
        future: Some(future),
    };
    let prepared = prepare_native_task(
        admission,
        label,
        work,
        Instant::now(),
        timeout,
        artifact_root,
        privacy,
    )?;
    spawn_prepared_native_task(prepared)?.publish()
}

/// Prepare admitted work without blocking the invoking runtime on filesystem
/// or lifecycle locks. The returned guard must be published only after the
/// caller finishes its own identity and privacy acknowledgment. Until then
/// the native future is never polled, and dropping either this future or its
/// returned guard abandons the launch without a background completion notice.
#[allow(clippy::too_many_arguments)]
pub fn spawn_owned_task_async<F>(
    admission: TaskAdmission,
    label: &str,
    owner: AgentCx,
    timeout: Duration,
    artifact_root: Option<&Path>,
    privacy: AuxiliaryPrivacySnapshot,
    future: F,
) -> impl Future<Output = Result<NativeTaskLaunch>> + Send + 'static
where
    F: Future<Output = Result<ToolOutput>> + Send + 'static,
{
    // Wrap eagerly, before constructing the async future: even a future that
    // is dropped without one poll must retire its payload under this owner.
    let work = OwnedWork {
        owner,
        hub: Arc::clone(&admission.2),
        future: Some(future),
    };
    let started = Instant::now();
    let label = label.to_owned();
    let artifact_root = artifact_root.map(Path::to_path_buf);
    async move {
        let prepared = prepare_native_task(
            admission,
            &label,
            work,
            started,
            timeout,
            artifact_root.as_deref(),
            privacy,
        )?;
        let owner = prepared.work.owner.clone();
        let attempt = Arc::clone(&prepared.attempt);
        let timeout = prepared.timeout;
        let _cancel_on_drop = CancelNativeAdmission(Arc::clone(&prepared.cancelled));
        let (sender, mut receiver) = asupersync::channel::oneshot::channel();
        // Reserve capacity before creating a real launch worker. spawn_blocking
        // may run inline when the invoking owner has no blocking pool.
        std::thread::Builder::new()
            .name(format!("pi-task-{}-admission", prepared.reservation.0))
            .spawn(move || {
                let _current = prepared.work.owner.cx().clone().set_current_restricted();
                let _hub = crate::agent_hub::enter_registry(Arc::clone(&prepared.work.hub));
                let result = spawn_prepared_native_task(prepared);
                // A disconnected receiver drops the armed launch whether it
                // disappeared before send or while the result was queued.
                let _ = sender.send_blocking(result);
            })
            .map_err(|error| {
                Error::tool(
                    "jobs",
                    format!("PI_JOBS_TASK_ADMISSION: failed to start launch worker: {error}"),
                )
            })?;
        let mut receiving = Box::pin(receiver.recv(owner.cx()));
        let received = loop {
            check_owner(&owner)?;
            attempt.check()?;
            check_task_deadline(started, timeout)?;
            let time = owner.time();
            let remaining = timeout
                .saturating_sub(started.elapsed())
                .min(TASK_POLL_INTERVAL);
            let sleep = Box::pin(time.sleep(remaining));
            match futures::future::select(receiving, sleep).await {
                futures::future::Either::Left((result, _)) => break result,
                futures::future::Either::Right(((), pending)) => receiving = pending,
            }
        };
        let launch = received.map_err(|error| {
            if error == asupersync::channel::oneshot::RecvError::Cancelled {
                Error::tool("jobs", "PI_JOBS_TASK_CANCELLED: task owner cancelled")
            } else {
                Error::tool(
                    "jobs",
                    format!("PI_JOBS_TASK_ADMISSION: launch worker stopped: {error}"),
                )
            }
        })??;
        launch.check()?;
        Ok(launch)
    }
}

/// Own an admitted task until its complete caller acknowledgment is ready.
/// The foreground guard only mutates registry state on drop; artifact cleanup
/// and future destruction stay on the task's worker, never the tool executor.
pub struct NativeTaskLaunch {
    job: ForegroundJob,
    artifact_cleanup: ArtifactCleanupOutcome,
    attempt: Arc<super::SessionSpawnAttempt>,
    owner: AgentCx,
    started: Instant,
    timeout: Duration,
}

impl NativeTaskLaunch {
    fn check(&self) -> Result<()> {
        let setup_error = |error| self.artifact_cleanup.with_partial_cleanup(error);
        check_owner(&self.owner).map_err(setup_error)?;
        self.attempt.check().map_err(setup_error)?;
        check_task_deadline(self.started, self.timeout).map_err(setup_error)
    }

    pub fn snapshot(&self) -> Result<JobSnapshot> {
        self.check()?;
        self.job
            .snapshot()
            .map_err(|error| self.artifact_cleanup.with_partial_cleanup(error))
    }

    /// Publish once, synchronously, after every fallible async preflight step.
    /// This transition is the first point at which the native future may run.
    pub fn publish(self) -> Result<JobSnapshot> {
        self.check()?;
        self.job
            .publish_background(self.attempt.generation())
            .map_err(|error| self.artifact_cleanup.with_partial_cleanup(error))
    }
}

struct PreparedNativeTask<F> {
    attempt: Arc<super::SessionSpawnAttempt>,
    work: OwnedWork<F>,
    label: String,
    started: Instant,
    timeout: Duration,
    artifact_root: Option<PathBuf>,
    privacy: AuxiliaryPrivacySnapshot,
    reservation: (String, u64, super::StartingJobSlot),
    cancelled: Arc<AtomicBool>,
}

struct CancelNativeAdmission(Arc<AtomicBool>);

impl Drop for CancelNativeAdmission {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments, clippy::needless_pass_by_value)]
fn prepare_native_task<F>(
    admission: TaskAdmission,
    label: &str,
    work: OwnedWork<F>,
    started: Instant,
    timeout: Duration,
    artifact_root: Option<&Path>,
    privacy: AuxiliaryPrivacySnapshot,
) -> Result<PreparedNativeTask<F>> {
    check_owner(&work.owner)?;
    if timeout.is_zero() || timeout > Duration::from_hours(24) {
        return Err(Error::tool(
            "jobs",
            "PI_JOBS_TASK_TIMEOUT: task budget must be positive and at most 24 hours",
        ));
    }
    if label.is_empty() || label.len() > MAX_TASK_LABEL_BYTES || label.chars().any(char::is_control)
    {
        return Err(Error::tool(
            "jobs",
            "PI_JOBS_TASK_LABEL: use a non-empty label of at most 256 bytes without control characters",
        ));
    }
    let protected_label = privacy.project_json(&serde_json::Value::String(label.to_string()))?;
    let Some(label) = protected_label.as_str() else {
        return Err(Error::tool(
            "jobs",
            "PI_JOBS_PRIVACY: task label projection changed shape",
        ));
    };
    let timeout = admission.1.map_or(timeout, |deadline| {
        timeout.min(deadline.saturating_duration_since(started))
    });
    check_task_deadline(started, timeout)?;
    admission.0.check()?;
    let reservation = reserve_job_slot()?;
    Ok(PreparedNativeTask {
        attempt: Arc::new(admission.0),
        work,
        label: label.to_string(),
        started,
        timeout,
        artifact_root: artifact_root.map(Path::to_path_buf),
        privacy,
        reservation,
        cancelled: Arc::new(AtomicBool::new(false)),
    })
}

fn check_task_deadline(started: Instant, timeout: Duration) -> Result<()> {
    if started.elapsed() >= timeout {
        return Err(Error::tool(
            "jobs",
            "PI_JOBS_TASK_TIMEOUT: original task deadline expired before launch",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_lines, clippy::significant_drop_tightening)]
fn spawn_prepared_native_task<F>(prepared: PreparedNativeTask<F>) -> Result<NativeTaskLaunch>
where
    F: Future<Output = Result<ToolOutput>> + Send + 'static,
{
    let PreparedNativeTask {
        attempt,
        work,
        label,
        started,
        timeout,
        artifact_root,
        privacy,
        reservation: (id, sequence, slot),
        cancelled,
    } = prepared;
    let owner_session_id = attempt.owner_session_id.as_str();
    let check_admission = || {
        check_owner(&work.owner)?;
        if cancelled.load(Ordering::Acquire) {
            return Err(Error::tool(
                "jobs",
                "PI_JOBS_TASK_CANCELLED: task launch abandoned",
            ));
        }
        attempt.check()?;
        check_task_deadline(started, timeout)
    };
    check_admission()?;
    // A peer may be stalled in filesystem setup while holding the lifecycle
    // lane. Queued native launches share the shell-job capacity limit and
    // must still retire when their owner, session or original deadline ends.
    // Reserve before waiting so that contention cannot create an unbounded
    // queue outside the ordinary eight-job admission limit.
    let _lifecycle = loop {
        check_admission()?;
        match lifecycle_lock().try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(TASK_POLL_INTERVAL);
            }
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return Err(Error::tool("jobs", "jobs lifecycle lock poisoned"));
            }
        }
    };
    check_admission()?;
    let (artifact_path, artifact, artifact_cleanup) =
        task_artifact(artifact_root.as_deref(), &id, check_admission)?;
    let artifact = Arc::new(Mutex::new(ArtifactSink::new(artifact, MAX_ARTIFACT_BYTES)));
    let tail = Arc::new(Mutex::new(TailBuffer::new(OUTPUT_TAIL_BYTES)));
    // Shutdown can publish its fence while artifact I/O holds the lifecycle
    // lane. Recheck generation, cancellation and the original deadline before
    // publication; waiting for the artifact lock never renews that deadline.
    let setup_error = |error| artifact_cleanup.with_partial_cleanup(error);
    check_admission().map_err(setup_error)?;
    #[cfg(test)]
    super::invoke_before_native_registry_publication_hook(owner_session_id);
    check_admission().map_err(setup_error)?;
    let handle = {
        let mut reg = registry()
            .lock()
            .map_err(|_| setup_error(Error::tool("jobs", "jobs registry poisoned")))?;
        attempt.check_publication(&reg).map_err(setup_error)?;
        let entry = JobEntry {
            schema: TASK_SCHEMA,
            result: None,
            result_bytes: 0,
            owner_session_id: owner_session_id.to_string(),
            hub_registry: Some(Arc::clone(&work.hub)),
            scope_lifecycle: attempt.scope_lifecycle.clone(),
            delivery: JobDelivery::Foreground,
            id: id.clone(),
            command: label,
            started_at_ms: now_ms(),
            sequence,
            settled_sequence: None,
            status: JobStatus::Running,
            exit_code: None,
            pid: None,
            artifact_path,
            artifact_cleanup: artifact_cleanup.clone(),
            tail: Arc::clone(&tail),
            artifact: Arc::clone(&artifact),
            output_complete: false,
            cancel_requested: false,
            // Means live owned work, including a host future with no PID.
            process_live: true,
            settled_snapshot: Arc::new(Mutex::new(None)),
            settled_notify: Arc::new(Notify::new()),
            cancel_deadline: Arc::new(CancelDeadline::new()),
        };
        let handle = JobWaitHandle {
            owner_session_id: owner_session_id.to_string(),
            hub_registry: entry.hub_registry.clone(),
            scope_lifecycle: entry.scope_lifecycle.clone(),
            id: id.clone(),
            settled_snapshot: Arc::clone(&entry.settled_snapshot),
            settled_notify: Arc::clone(&entry.settled_notify),
            cancel_deadline: Arc::clone(&entry.cancel_deadline),
        };
        reg.jobs.insert(id.clone(), entry);
        slot.commit(&mut reg);
        handle
    };
    // The caller retains cleanup ownership if the OS refuses a thread.
    let resources = Arc::new(Mutex::new(Some(TaskResources {
        id: id.clone(),
        artifact,
        tail,
        started: false,
        settled: false,
    })));
    let worker_resources = Arc::clone(&resources);
    let native_owner = NativeTaskOwner {
        session: owner_session_id.to_string(),
        job: id.clone(),
    };
    let owner = work.owner.clone();
    let worker = std::thread::Builder::new().name(format!("pi-task-{id}"))
        .spawn(move || {
            // This dedicated thread runs a current-thread runtime below.
            // All native registrations, including later workflow waves,
            // inherit this immutable owner without async task migration.
            let _native_scope = NativeTaskScope::enter(native_owner);
            let _hub_scope = crate::agent_hub::enter_registry(Arc::clone(&work.hub));
            let Some(mut resources) = worker_resources.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).take()
            else { return; };
            resources.started = true;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<TaskOutcome> {
                let runtime = asupersync::runtime::RuntimeBuilder::current_thread().build()
                    .map_err(|_| Error::tool("jobs", "PI_JOBS_TASK_RUNTIME: unable to start task runtime"))?;
                Ok(runtime.block_on(work.run(&resources.id, started, timeout)))
            }));
            let (status, result) = match outcome {
                Ok(Ok(TaskOutcome::Completed(result))) => {
                    let output = result.unwrap_or_else(|error| error_output(&error.to_string()));
                    let status = if output.is_error { JobStatus::Failed } else { JobStatus::Exited };
                    (status, output)
                }
                Ok(Ok(TaskOutcome::Cancelled)) => (JobStatus::Killed, error_output(
                    "PI_JOBS_TASK_CANCELLED: task cancelled; prior side effects may remain",
                )),
                Ok(Ok(TaskOutcome::TimedOut)) => (JobStatus::TimedOut, error_output(
                    "PI_JOBS_TASK_TIMEOUT: task budget exhausted; prior side effects may remain",
                )),
                Ok(Err(_)) => (JobStatus::Failed, error_output("PI_JOBS_TASK_RUNTIME: unable to start task runtime")),
                Err(_) => (JobStatus::Failed, error_output("PI_JOBS_TASK_PANIC: background task failed; prior side effects may remain")),
            };
            resources.finish(status, result, &privacy);
        });
    if let Err(error) = worker {
        let cleanup = resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(cleanup);
        registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .jobs
            .remove(&id);
        return Err(setup_error(Error::tool(
            "jobs",
            format!("PI_JOBS_TASK_SPAWN: {error}"),
        )));
    }
    let launch = NativeTaskLaunch {
        artifact_cleanup,
        job: ForegroundJob {
            handle,
            armed: true,
        },
        attempt,
        owner,
        started,
        timeout,
    };
    #[cfg(test)]
    super::invoke_after_registry_publication_hook(
        &launch.attempt.owner_session_id,
        &launch.job.handle.id,
    );
    Ok(launch)
}

fn check_owner(owner: &AgentCx) -> Result<()> {
    owner
        .checkpoint()
        .map_err(|_| Error::tool("jobs", "PI_JOBS_TASK_CANCELLED: task owner cancelled"))?;
    let capabilities = owner.capabilities();
    if !capabilities.spawn || !capabilities.io || !capabilities.time {
        return Err(Error::tool(
            "jobs",
            "PI_JOBS_TASK_CAPABILITY: background tasks require the owner's spawn, I/O and timer capabilities",
        ));
    }
    Ok(())
}

fn task_artifact(
    root: Option<&Path>,
    id: &str,
    checkpoint: impl Fn() -> Result<()>,
) -> Result<(std::path::PathBuf, std::fs::File, ArtifactCleanupOutcome)> {
    checkpoint()?;
    let root = root.map_or_else(
        || crate::config::Config::global_dir().join("tool-output-artifacts"),
        Path::to_path_buf,
    );
    let directory = root.join("jobs");
    std::fs::create_dir_all(&directory)
        .map_err(|error| Error::tool("jobs", format!("PI_JOBS_TASK_ARTIFACT: {error}")))?;
    let _budget = acquire_artifact_budget_lock(&directory, &checkpoint)?;
    let cleanup = enforce_artifact_retention(
        &directory,
        ArtifactRetentionPolicy::from_environment()?,
        MAX_TOTAL_ARTIFACT_BYTES,
        MAX_ARTIFACT_FILES,
        MIN_RETAINED_ARTIFACT_FILES,
        &checkpoint,
    )?;
    let (path, file) = create_job_artifact(&directory, id).map_err(|error| {
        cleanup.with_partial_cleanup(Error::tool(
            "jobs",
            format!("PI_JOBS_TASK_ARTIFACT: {error}"),
        ))
    })?;
    Ok((path, file, cleanup))
}

struct OwnedWork<F> {
    owner: AgentCx,
    hub: crate::agent_hub::SharedHub,
    future: Option<F>,
}

impl<F> Drop for OwnedWork<F> {
    fn drop(&mut self) {
        let _guard = self.owner.cx().clone().set_current_restricted();
        let _hub = crate::agent_hub::enter_registry(Arc::clone(&self.hub));
        drop(self.future.take());
    }
}

enum TaskOutcome {
    Completed(Result<ToolOutput>),
    Cancelled,
    TimedOut,
}

impl<F: Future<Output = Result<ToolOutput>>> OwnedWork<F> {
    async fn run(mut self, id: &str, started: Instant, timeout: Duration) -> TaskOutcome {
        let Some(future) = self.future.take() else {
            return TaskOutcome::Completed(Err(Error::tool(
                "jobs",
                "PI_JOBS_TASK_STATE: missing task future",
            )));
        };
        let mut future = Box::pin(crate::agent_hub::with_registry(
            Arc::clone(&self.hub),
            self.owner.with_current(future),
        ));
        loop {
            if task_cancelled(id) || self.owner.checkpoint().is_err() {
                return TaskOutcome::Cancelled;
            }
            if started.elapsed() >= timeout {
                return TaskOutcome::TimedOut;
            }
            // Setup and logical acknowledgment may include several awaits.
            // Never poll user work, including child readiness or progress,
            // while its launching caller still owns an unpublished guard.
            if !task_published(id) {
                asupersync::time::sleep(asupersync::time::wall_now(), TASK_POLL_INTERVAL).await;
                continue;
            }
            // The monitor's timer lives in this worker runtime. Only the
            // task future is polled under the captured caller's context, so
            // a cancelled caller cannot park its own cleanup monitor.
            let sleep = Box::pin(asupersync::time::sleep(
                asupersync::time::wall_now(),
                TASK_POLL_INTERVAL,
            ));
            match futures::future::select(future, sleep).await {
                futures::future::Either::Left((result, _)) => {
                    if task_cancelled(id) || self.owner.checkpoint().is_err() {
                        return TaskOutcome::Cancelled;
                    }
                    return if started.elapsed() >= timeout {
                        TaskOutcome::TimedOut
                    } else {
                        TaskOutcome::Completed(result)
                    };
                }
                futures::future::Either::Right(((), pending)) => future = pending,
            }
        }
    }
}

fn task_cancelled(id: &str) -> bool {
    let reg = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reg.shutting_down || reg.jobs.get(id).is_none_or(|job| job.cancel_requested)
}

fn task_published(id: &str) -> bool {
    registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .jobs
        .get(id)
        .is_some_and(|job| job.delivery == JobDelivery::Background)
}

struct TaskResources {
    id: String,
    artifact: Arc<Mutex<ArtifactSink>>,
    tail: Arc<Mutex<TailBuffer>>,
    started: bool,
    settled: bool,
}

impl TaskResources {
    fn finish(
        &mut self,
        mut status: JobStatus,
        mut result: ToolOutput,
        privacy: &AuxiliaryPrivacySnapshot,
    ) {
        {
            let mut reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(job) = reg.jobs.get_mut(&self.id) {
                // Completion/cancellation linearizes before any result is
                // projected or persisted. No late cancellation can change a
                // completed task's artifact, notice or structured result.
                if job.cancel_requested
                    && !matches!(status, JobStatus::Killed | JobStatus::TimedOut)
                {
                    status = JobStatus::Killed;
                    result = error_output(
                        "PI_JOBS_TASK_CANCELLED: task cancelled during result publication; prior side effects may remain",
                    );
                }
                job.process_live = false;
                // Keep only an explicitly published, already-screened partial
                // on interruption. Generic failures (including privacy refusal
                // and panic) discard it. Capture under the same fence that
                // prevents late progress from changing the terminal result.
                if matches!(status, JobStatus::Killed | JobStatus::TimedOut)
                    && let Some(details) = job
                        .result
                        .as_ref()
                        .and_then(|output| output.details.as_ref())
                    && details.get("schema").and_then(serde_json::Value::as_str)
                        == Some(PROGRESS_SCHEMA)
                    && let Some(partial) = details.get("partialResult")
                {
                    result.details = Some(serde_json::json!({
                        "schema": INTERRUPTED_SCHEMA, "partialResult": partial,
                    }));
                    result.content.push(ContentBlock::Text(TextContent::new(
                        "Confirmed partial results are available in job details; unfinished work has stopped.",
                    )));
                }
            }
        }
        let interrupted = result.details.as_ref().is_some_and(|details| {
            details.get("schema").and_then(serde_json::Value::as_str) == Some(INTERRUPTED_SCHEMA)
        });
        let protected = if interrupted {
            protect_exact_result(&result, privacy)
        } else {
            protect_result(&result, privacy)
        };
        let result = protected.unwrap_or_else(|_| {
            if matches!(status, JobStatus::Exited | JobStatus::Failed) {
                status = JobStatus::Failed;
            }
            error_output(
                "PI_JOBS_TASK_RESULT_WITHHELD: result exceeded the 1 MiB budget or failed privacy projection; no raw output was retained",
            )
        });
        let encoded = serde_json::to_vec(&result).unwrap_or_default();
        {
            let mut artifact = self
                .artifact
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            artifact.write(&encoded);
            artifact.seal();
        }
        {
            let mut tail = self
                .tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for block in &result.content {
                if let ContentBlock::Text(text) = block {
                    tail.push(text.text.as_bytes());
                    tail.push(b"\n");
                }
            }
            tail.seal();
        }
        {
            let mut reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(job) = reg.jobs.get_mut(&self.id) {
                job.result = Some(result);
                job.result_bytes = encoded.len();
            }
        }
        settle_job_and_enqueue_notice(&self.id, status, None, true);
        self.settled = true;
    }
}

impl Drop for TaskResources {
    fn drop(&mut self) {
        self.artifact
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .seal();
        self.tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .seal();
        if !self.settled {
            {
                let mut reg = registry()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(job) = reg
                    .jobs
                    .get_mut(&self.id)
                    .filter(|job| !job.status.settled())
                {
                    // finish itself can unwind after the work future has been
                    // caught. Never freeze a running progress wrapper as a
                    // failed terminal result in that emergency path.
                    job.process_live = false;
                    let result = error_output(
                        "PI_JOBS_TASK_PUBLICATION: task ended without complete result publication",
                    );
                    job.result_bytes = serde_json::to_vec(&result).map_or(0, |bytes| bytes.len());
                    job.result = Some(result);
                }
            }
            if self.started {
                settle_job_and_enqueue_notice(&self.id, JobStatus::Failed, None, false);
            } else {
                settle_job_without_notice(&self.id, JobStatus::Failed, None, false);
            }
        }
    }
}

fn error_output(message: &str) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(TextContent::new(message))],
        details: None,
        is_error: true,
    }
}

/// Serialization stops at the bound before allocating a JSON value or copying
/// an oversized child result. A partial projection is never published.
struct BoundedJson(Vec<u8>);

impl Write for BoundedJson {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_TASK_RESULT_BYTES.saturating_sub(self.0.len()) {
            return Err(std::io::Error::other("PI_JOBS_TASK_RESULT_LIMIT"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn protect_result(result: &ToolOutput, privacy: &AuxiliaryPrivacySnapshot) -> Result<ToolOutput> {
    let mut encoded = BoundedJson(Vec::new());
    serde_json::to_writer(&mut encoded, result)
        .map_err(|_| Error::tool("jobs", "PI_JOBS_TASK_RESULT_LIMIT: result exceeds 1 MiB"))?;
    let value = serde_json::from_slice(&encoded.0)?;
    let projected = privacy.project_json(&value)?;
    encoded.0.clear();
    serde_json::to_writer(&mut encoded, &projected).map_err(|_| {
        Error::tool(
            "jobs",
            "PI_JOBS_TASK_RESULT_LIMIT: projected result exceeds 1 MiB",
        )
    })?;
    serde_json::from_value(projected).map_err(|error| {
        Error::tool(
            "jobs",
            format!("PI_JOBS_PRIVACY: invalid result projection: {error}"),
        )
    })
}

fn protect_exact_result(
    result: &ToolOutput,
    privacy: &AuxiliaryPrivacySnapshot,
) -> Result<ToolOutput> {
    let protected = protect_result(result, privacy)?;
    // protect_result bounds both serializations before these value copies.
    if serde_json::to_value(result)? != serde_json::to_value(&protected)? {
        return Err(Error::tool(
            "jobs",
            "PI_JOBS_TASK_PROGRESS_PRIVACY: projection changed typed progress; result withheld",
        ));
    }
    Ok(protected)
}

#[cfg(test)]
mod progress_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_completion::AuxiliaryPrivacy;
    use serde_json::json;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};

    #[allow(clippy::too_many_arguments)]
    fn spawn_owned_task<F>(
        owner_session_id: &str,
        label: &str,
        owner: AgentCx,
        timeout: Duration,
        artifact_root: Option<&Path>,
        privacy: AuxiliaryPrivacySnapshot,
        future: F,
    ) -> Result<JobSnapshot>
    where
        F: Future<Output = Result<ToolOutput>> + Send + 'static,
    {
        super::spawn_owned_task(
            admit_owned_task(owner_session_id)?,
            label,
            owner,
            timeout,
            artifact_root,
            privacy,
            future,
        )
    }

    fn privacy() -> AuxiliaryPrivacySnapshot {
        AuxiliaryPrivacySnapshot::from_privacy(AuxiliaryPrivacy::from_settings(None))
    }

    fn output(text: &str) -> ToolOutput {
        ToolOutput {
            content: vec![ContentBlock::Text(TextContent::new(text))],
            details: Some(json!({"answer": 42, "items": [1, 2, 3]})),
            is_error: false,
        }
    }

    fn owner_id() -> String {
        format!("task-test-{}", uuid::Uuid::new_v4().simple())
    }

    fn settle(owner: &str, id: &str) -> JobSnapshot {
        let snapshot = super::super::wait(owner, id, Duration::from_secs(10)).expect("job settles"); // ubs:ignore test helper requires bounded native settlement
        assert_ne!(snapshot.status, "running", "background task must terminate"); // ubs:ignore test assertion rejects an unfinished task
        snapshot
    }

    struct PendingDrop {
        dropped: Arc<AtomicBool>,
        restricted_drop: Option<Arc<AtomicBool>>,
    }

    impl Future for PendingDrop {
        type Output = Result<ToolOutput>;
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Pending
        }
    }

    impl Drop for PendingDrop {
        fn drop(&mut self) {
            if let Some(observed) = &self.restricted_drop {
                observed.store(
                    asupersync::Cx::current().is_some_and(|cx| !cx.capabilities().io),
                    Ordering::Release,
                );
            }
            self.dropped.store(true, Ordering::Release);
        }
    }

    #[test]
    fn unpolled_native_admission_drops_payload_under_its_original_parent_hub() {
        struct HubDrop {
            expected: crate::agent_hub::SharedHub,
            observed: Arc<AtomicBool>,
        }

        impl Future for HubDrop {
            type Output = Result<ToolOutput>;

            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
                panic!("unpublished work must never be polled")
            }
        }

        impl Drop for HubDrop {
            fn drop(&mut self) {
                self.observed.store(
                    Arc::ptr_eq(&self.expected, &crate::agent_hub::current_registry()),
                    Ordering::Release,
                );
            }
        }

        let _guard = super::super::process_test_guard();
        let session = owner_id();
        let first_scope = super::super::JobSessionScope::fixed(session.clone());
        let second_scope = super::super::JobSessionScope::fixed(session.clone());
        let first = first_scope.agent_hub_for_session(&session).unwrap();
        let second = second_scope.agent_hub_for_session(&session).unwrap();
        let admission = {
            let _owner = crate::agent_hub::enter_registry(Arc::clone(&first));
            admit_owned_task(&session).unwrap()
        };
        let observed = Arc::new(AtomicBool::new(false));
        {
            let _foreign = crate::agent_hub::enter_registry(Arc::clone(&second));
            let launch = spawn_owned_task_async(
                admission,
                "never polled",
                AgentCx::for_request(),
                Duration::from_secs(5),
                None,
                AuxiliaryPrivacySnapshot::from_privacy(
                    crate::text_completion::AuxiliaryPrivacy::default(),
                ),
                HubDrop {
                    expected: first,
                    observed: Arc::clone(&observed),
                },
            );
            drop(launch);
            assert!(Arc::ptr_eq(&second, &crate::agent_hub::current_registry()));
        }
        assert!(observed.load(Ordering::Acquire));
        assert!(super::super::list(&session).unwrap().is_empty());
        assert!(!super::super::has_pending_work(&session).unwrap());
    }

    #[test]
    fn retired_scope_rejects_queued_native_work_before_its_first_poll() {
        let _guard = super::super::process_test_guard();
        let session = owner_id();
        let root = tempfile::tempdir().unwrap();
        let scope = super::super::JobSessionScope::fixed(session.clone());
        let hub = scope.agent_hub_for_session(&session).unwrap();
        let _hub = crate::agent_hub::enter_registry(Arc::clone(&hub));
        let admission = admit_owned_task(&session).unwrap();
        let probe = Arc::new(AdmissionProbe::default());
        let hook = super::super::tests::install_spawn_background_test_hooks(
            super::super::SpawnBackgroundTestHooks {
                owner_session_id: Some(session.clone()),
                before_native_registry_publication: Some({
                    let scope = scope.clone();
                    Arc::new(move || drop(scope.begin_shutdown().unwrap()))
                }),
                ..super::super::SpawnBackgroundTestHooks::default()
            },
        );
        let error = super::spawn_owned_task(
            admission,
            "scope closure race",
            AgentCx::for_request(),
            Duration::from_secs(10),
            Some(root.path()),
            privacy(),
            QueuedWork(Arc::clone(&probe)),
        )
        .expect_err("a retained admission cannot publish after scope retirement");
        drop(hook);
        assert!(error.to_string().contains("PI_JOBS_SCOPE_CLOSED"));
        assert!(!probe.polled.load(Ordering::Acquire));
        assert_eq!(probe.drops.load(Ordering::Acquire), 1);
        assert!(super::super::list(&session).unwrap().is_empty());
        assert!(!super::super::has_pending_work(&session).unwrap());
        assert!(admit_owned_task(&session).is_err());
        assert!(
            hub.lock()
                .unwrap()
                .register("late", "must not start")
                .is_err()
        );
        futures::executor::block_on(scope.begin_shutdown().unwrap().finish()).unwrap();
    }

    #[derive(Default)]
    struct AdmissionProbe {
        polled: AtomicBool,
        drops: std::sync::atomic::AtomicUsize,
        original_owner_drop: AtomicBool,
    }

    struct QueuedWork(Arc<AdmissionProbe>);

    impl Future for QueuedWork {
        type Output = Result<ToolOutput>;

        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            self.0.polled.store(true, Ordering::Release);
            Poll::Pending
        }
    }

    impl Drop for QueuedWork {
        fn drop(&mut self) {
            self.0.drops.fetch_add(1, Ordering::AcqRel);
            // Test callers install an unrelated context with no I/O authority.
            // Retirement must restore the task's explicit, capable owner.
            self.0.original_owner_drop.store(
                asupersync::Cx::current().is_some_and(|cx| cx.capabilities().io),
                Ordering::Release,
            );
        }
    }

    fn assert_rejected_admission(
        session: &str,
        root: &Path,
        probe: &AdmissionProbe,
        starting_jobs: usize,
    ) {
        assert!(!probe.polled.load(Ordering::Acquire));
        assert_eq!(probe.drops.load(Ordering::Acquire), 1);
        assert!(probe.original_owner_drop.load(Ordering::Acquire));
        assert!(!root.join("jobs").exists());
        assert!(super::super::list(session).expect("owner jobs").is_empty());
        assert!(super::super::take_completion_notices(session).is_empty());
        assert!(!super::super::has_pending_work(session).expect("owner admission"));
        let reg = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(reg.starting_jobs, starting_jobs);
        assert!(!reg.owner_spawns_in_flight.contains_key(session));
        assert!(!reg.owner_shutdown_generations.contains_key(session));
    }

    fn wait_for_native_admission_cleanup(session: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let retired = {
                let reg = registry()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                !reg.owner_spawns_in_flight.contains_key(session)
                    && !reg.jobs.values().any(|job| job.owner_session_id == session)
            };
            if retired {
                return;
            }
            assert!(Instant::now() < deadline, "native admission did not retire");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn unpolled_and_rejected_async_native_work_keep_the_original_drop_owner() {
        let _guard = super::super::process_test_guard();
        for poll in [false, true] {
            let session = owner_id();
            let context = {
                let restricted =
                    asupersync::Cx::for_request().restrict::<asupersync::cx::cap::None>();
                let _scope = restricted.set_current_restricted();
                AgentCx::for_current_or_request()
            };
            let dropped = Arc::new(AtomicBool::new(false));
            let restricted_drop = Arc::new(AtomicBool::new(false));
            let launch = spawn_owned_task_async(
                admit_owned_task(&session).expect("native admission"),
                "restricted async task",
                context,
                Duration::from_secs(30),
                None,
                privacy(),
                PendingDrop {
                    dropped: Arc::clone(&dropped),
                    restricted_drop: Some(Arc::clone(&restricted_drop)),
                },
            );
            let _ambient = asupersync::Cx::for_request().set_current_restricted();
            if poll {
                let error = futures::executor::block_on(launch)
                    .err()
                    .expect("restricted owner must be refused");
                assert!(error.to_string().contains("PI_JOBS_TASK_CAPABILITY"));
            } else {
                drop(launch);
            }
            assert!(dropped.load(Ordering::Acquire));
            assert!(restricted_drop.load(Ordering::Acquire));
            wait_for_native_admission_cleanup(&session);
            assert!(super::super::take_completion_notices(&session).is_empty());
        }
    }

    #[test]
    fn async_native_admission_keeps_the_current_thread_abort_loop_responsive() {
        let _guard = super::super::process_test_guard();
        let _shutdown_isolation = super::super::ShutdownCapacityIsolationGuard::acquire();
        let root = tempfile::tempdir().expect("native admission root");
        let session = owner_id();
        let owner = AgentCx::for_request();
        let probe = Arc::new(AdmissionProbe::default());
        let admission = admit_owned_task(&session).expect("native admission");
        let lifecycle = lifecycle_lock().lock().expect("hold peer lifecycle lane");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("current-thread runtime");
        let (result, ()) = runtime.block_on(async {
            futures::join!(
                spawn_owned_task_async(
                    admission,
                    "abort-responsive native task",
                    owner.clone(),
                    Duration::from_secs(2),
                    Some(root.path()),
                    privacy(),
                    QueuedWork(Arc::clone(&probe)),
                ),
                async {
                    asupersync::time::sleep(
                        asupersync::time::wall_now(),
                        Duration::from_millis(20),
                    )
                    .await;
                    owner.cancel_with(
                        asupersync::types::CancelKind::User,
                        Some("abort from the same current-thread runtime"),
                    );
                },
            )
        });
        // Release before assertions, including if a regressed synchronous
        // launch blocked the abort future until its own timeout elapsed.
        drop(lifecycle);
        let error = result.err().expect("same-runtime abort must refuse launch");
        wait_for_native_admission_cleanup(&session);
        assert!(error.to_string().contains("PI_JOBS_TASK_CANCELLED"));
        assert_rejected_admission(&session, root.path(), &probe, 0);
    }

    #[test]
    fn async_native_admission_stops_waiting_while_setup_is_stalled() {
        let _guard = super::super::process_test_guard();
        for reason in ["deadline", "owner", "session"] {
            let root = tempfile::tempdir().expect("native admission root");
            let session = owner_id();
            let owner = AgentCx::for_request();
            let probe = Arc::new(AdmissionProbe::default());
            let gate = Arc::new(super::super::tests::SpawnHookGate::default());
            let hook_gate = Arc::clone(&gate);
            let _hooks = super::super::tests::install_spawn_background_test_hooks(
                super::super::SpawnBackgroundTestHooks {
                    owner_session_id: Some(session.clone()),
                    before_native_registry_publication: Some(Arc::new(move || {
                        hook_gate.enter_and_wait();
                    })),
                    ..super::super::SpawnBackgroundTestHooks::default()
                },
            );
            let mut launch = Box::pin(spawn_owned_task_async(
                admit_owned_task(&session).expect("native admission"),
                "stalled native setup",
                owner.clone(),
                if reason == "deadline" {
                    Duration::from_secs(1)
                } else {
                    Duration::from_secs(30)
                },
                Some(root.path()),
                privacy(),
                QueuedWork(Arc::clone(&probe)),
            ));
            let mut task = Context::from_waker(futures::task::noop_waker_ref());
            assert!(launch.as_mut().poll(&mut task).is_pending());
            gate.wait_until_entered();
            let shutdown = if reason == "session" {
                Some(super::super::SessionShutdownAttempt::begin(&session).expect("close owner"))
            } else {
                None
            };
            if reason == "owner" {
                owner.cancel_with(
                    asupersync::types::CancelKind::User,
                    Some("cancel while native setup is stalled"),
                );
            }
            let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
                .build()
                .expect("current-thread runtime");
            let result = runtime.block_on(launch);
            // The launch thread remains inside the hook when the caller
            // regains control. A receiver-only wait would hit the hook's own
            // timeout and fail assert_not_timed_out after cleanup.
            gate.release();
            let error = result.err().expect("stalled admission must be refused");
            wait_for_native_admission_cleanup(&session);
            if let Some(shutdown) = shutdown {
                shutdown.finish_success().expect("retire owner shutdown");
            }
            gate.assert_not_timed_out();
            let expected = match reason {
                "deadline" => "PI_JOBS_TASK_TIMEOUT",
                "owner" => "PI_JOBS_TASK_CANCELLED",
                _ => "PI_JOBS_SESSION_CLOSING",
            };
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!probe.polled.load(Ordering::Acquire));
            assert_eq!(probe.drops.load(Ordering::Acquire), 1);
            assert!(probe.original_owner_drop.load(Ordering::Acquire));
            assert!(super::super::take_completion_notices(&session).is_empty());
            assert_eq!(
                registry().lock().expect("released capacity").starting_jobs,
                0
            );
        }
    }

    #[test]
    fn async_native_admission_reserves_capacity_before_dispatch() {
        let _guard = super::super::process_test_guard();
        let _shutdown_isolation = super::super::ShutdownCapacityIsolationGuard::acquire();
        let root = tempfile::tempdir().expect("native admission root");
        let session = owner_id();
        let lifecycle = lifecycle_lock().lock().expect("hold peer lifecycle lane");
        let mut task = Context::from_waker(futures::task::noop_waker_ref());
        let mut launches = Vec::new();
        let mut probes = Vec::new();
        let mut all_pending = true;
        for _ in 0..super::super::MAX_CONCURRENT_JOBS {
            let probe = Arc::new(AdmissionProbe::default());
            let mut launch = Box::pin(spawn_owned_task_async(
                admit_owned_task(&session).expect("native admission"),
                "capacity-bound native task",
                AgentCx::for_request(),
                Duration::from_secs(30),
                Some(root.path()),
                privacy(),
                QueuedWork(Arc::clone(&probe)),
            ));
            all_pending &= launch.as_mut().poll(&mut task).is_pending();
            launches.push(launch);
            probes.push(probe);
        }
        let reserved = registry().lock().expect("reserved capacity").starting_jobs;
        let excess_probe = Arc::new(AdmissionProbe::default());
        let mut excess = Box::pin(spawn_owned_task_async(
            admit_owned_task(&session).expect("excess admission"),
            "over-capacity native task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            QueuedWork(Arc::clone(&excess_probe)),
        ));
        let rejected = matches!(excess.as_mut().poll(&mut task), Poll::Ready(Err(error))
            if error.to_string().contains("PI_JOBS_AT_CAPACITY"));
        drop(excess);
        drop(launches);
        drop(lifecycle);
        wait_for_native_admission_cleanup(&session);
        assert!(all_pending);
        assert_eq!(reserved, super::super::MAX_CONCURRENT_JOBS);
        assert!(
            rejected,
            "the ninth task must not create a waiting launch worker"
        );
        probes.push(excess_probe);
        for probe in probes {
            assert_rejected_admission(&session, root.path(), &probe, 0);
        }
    }

    #[test]
    fn abandoned_native_handoff_never_polls_work_or_emits_a_notice() {
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("native admission root");
        let session = owner_id();
        let probe = Arc::new(AdmissionProbe::default());
        let gate = Arc::new(super::super::tests::SpawnHookGate::default());
        let hook_gate = Arc::clone(&gate);
        let _hooks = super::super::tests::install_spawn_background_test_hooks(
            super::super::SpawnBackgroundTestHooks {
                owner_session_id: Some(session.clone()),
                after_registry_publication: Some(Arc::new(move |_| hook_gate.enter_and_wait())),
                ..super::super::SpawnBackgroundTestHooks::default()
            },
        );
        let mut launch = Box::pin(spawn_owned_task_async(
            admit_owned_task(&session).expect("native admission"),
            "abandoned native handoff",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            QueuedWork(Arc::clone(&probe)),
        ));
        let mut task = Context::from_waker(futures::task::noop_waker_ref());
        assert!(launch.as_mut().poll(&mut task).is_pending());
        gate.wait_until_entered();
        let unpublished = registry()
            .lock()
            .expect("unpublished native task")
            .jobs
            .values()
            .any(|job| job.owner_session_id == session && job.delivery == JobDelivery::Foreground);
        drop(launch);
        gate.release();
        wait_for_native_admission_cleanup(&session);
        gate.assert_not_timed_out();
        assert!(unpublished, "the race must include an actual admitted task");
        assert!(!probe.polled.load(Ordering::Acquire));
        assert_eq!(probe.drops.load(Ordering::Acquire), 1);
        assert!(probe.original_owner_drop.load(Ordering::Acquire));
        assert!(super::super::take_completion_notices(&session).is_empty());
    }

    #[test]
    fn native_work_waits_for_final_acknowledgment_and_stale_guards_cannot_publish() {
        let _guard = super::super::process_test_guard();
        for action in ["drop", "queued", "publish", "owner", "deadline", "session"] {
            let root = tempfile::tempdir().expect("native admission root");
            let session = owner_id();
            let owner = AgentCx::for_request();
            let probe = Arc::new(AdmissionProbe::default());
            let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
                .build()
                .expect("current-thread runtime");
            let mut launch = runtime
                .block_on(spawn_owned_task_async(
                    admit_owned_task(&session).expect("native admission"),
                    "guarded native task",
                    owner.clone(),
                    Duration::from_secs(30),
                    Some(root.path()),
                    privacy(),
                    QueuedWork(Arc::clone(&probe)),
                ))
                .expect("guarded native admission");
            let snapshot = launch.snapshot().expect("unpublished snapshot");
            std::thread::sleep(Duration::from_millis(50));
            assert!(!probe.polled.load(Ordering::Acquire));
            assert!(
                super::super::list(&session)
                    .expect("visible jobs")
                    .is_empty()
            );
            assert!(super::super::take_completion_notices(&session).is_empty());
            if action == "publish" {
                let published = launch.publish().expect("final native acknowledgment");
                assert_eq!(snapshot.id, published.id);
                let deadline = Instant::now() + Duration::from_secs(2);
                while !probe.polled.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let polled = probe.polled.load(Ordering::Acquire);
                let cancelled = super::super::cancel(&session, &published.id)
                    .expect("cancel published native task");
                assert!(polled, "published task must become executable");
                assert_eq!(cancelled.status, "killed");
                assert_eq!(probe.drops.load(Ordering::Acquire), 1);
                continue;
            }
            let shutdown = if action == "session" {
                Some(super::super::SessionShutdownAttempt::begin(&session).expect("close owner"))
            } else {
                None
            };
            if action == "owner" {
                owner.cancel_with(
                    asupersync::types::CancelKind::User,
                    Some("cancel acknowledgment"),
                );
            }
            if action == "deadline" {
                // The stalled-setup regression exercises the real timer.
                // Expire this retained guard after successful admission so
                // slow builders still reach the intended publication seam.
                launch.timeout = Duration::ZERO;
            }
            if action == "drop" {
                drop(launch);
            } else if action == "queued" {
                // Exercise the ready-but-never-received handoff with the
                // same channel used by the real admission worker.
                let (sender, receiver) = asupersync::channel::oneshot::channel();
                assert!(sender.send_blocking(launch).is_ok());
                drop(receiver);
            } else {
                // Exercise propagation of an already committed cleanup across
                // the final caller acknowledgment. Rotation is covered in jobs.rs.
                launch.artifact_cleanup.removed_files = 1;
                launch.artifact_cleanup.reclaimed_bytes = 4;
                let error = launch.publish().expect_err("stale handoff must be refused");
                let expected = match action {
                    "owner" => "PI_JOBS_TASK_CANCELLED",
                    "deadline" => "PI_JOBS_TASK_TIMEOUT",
                    _ => "PI_JOBS_SESSION_CLOSING",
                };
                let Error::Tool { tool, message } = error else {
                    panic!("lost native admission error: {error}");
                };
                assert_eq!(tool, "jobs");
                assert!(message.starts_with(expected), "{message}");
                assert!(message.contains("removedFiles=1, reclaimedBytes=4"));
            }
            wait_for_native_admission_cleanup(&session);
            if let Some(shutdown) = shutdown {
                shutdown.finish_success().expect("retire owner shutdown");
            }
            assert!(!probe.polled.load(Ordering::Acquire));
            assert_eq!(probe.drops.load(Ordering::Acquire), 1);
            assert!(probe.original_owner_drop.load(Ordering::Acquire));
            assert!(super::super::take_completion_notices(&session).is_empty());
        }
    }

    #[test]
    fn lifecycle_contention_respects_native_cancellation_deadline_and_shutdown() {
        let _guard = super::super::process_test_guard();
        let _shutdown_isolation = super::super::ShutdownCapacityIsolationGuard::acquire();
        for reason in ["deadline", "owner", "session"] {
            let root = tempfile::tempdir().expect("native admission root");
            let session = owner_id();
            let admission = admit_owned_task(&session).expect("capture native admission");
            let owner = AgentCx::for_request();
            let worker_owner = owner.clone();
            let worker_root = root.path().to_path_buf();
            let probe = Arc::new(AdmissionProbe::default());
            let worker_probe = Arc::clone(&probe);
            let baseline_starting = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .starting_jobs;
            let lifecycle = lifecycle_lock().lock().expect("hold peer lifecycle lane");
            let (completed, completion) = std::sync::mpsc::sync_channel(1);
            let worker = std::thread::spawn(move || {
                let restricted =
                    asupersync::Cx::for_request().restrict::<asupersync::cx::cap::None>();
                let _caller = restricted.set_current_restricted();
                let result = super::spawn_owned_task(
                    admission,
                    "queued native task",
                    worker_owner,
                    if reason == "deadline" {
                        Duration::from_millis(100)
                    } else {
                        Duration::from_secs(30)
                    },
                    Some(&worker_root),
                    privacy(),
                    QueuedWork(worker_probe),
                )
                .map(|snapshot| snapshot.id)
                .map_err(|error| error.to_string());
                let _ = completed.send(result.clone());
                result
            });

            let mut reserved = reason == "deadline";
            if !reserved {
                let deadline = Instant::now() + Duration::from_secs(3);
                while !worker.is_finished() && Instant::now() < deadline {
                    reserved = registry()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .starting_jobs
                        > baseline_starting;
                    if reserved {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let shutdown = if reason == "session" {
                Some(super::super::SessionShutdownAttempt::begin(&session).expect("close owner"))
            } else {
                None
            };
            if reason == "owner" {
                owner.cancel_with(
                    asupersync::types::CancelKind::User,
                    Some("cancel native launch behind peer lifecycle lane"),
                );
            }
            let before_release = completion.recv_timeout(Duration::from_secs(3));
            // Release the contended lane before assertions, including on a
            // regressed blocking acquisition, so test failure cannot strand
            // the caller or poison the process-wide lifecycle mutex.
            drop(lifecycle);
            let joined = worker.join().expect("native lifecycle admission");
            if let Ok(id) = &joined {
                let _ = super::super::cancel(&session, id);
            }
            if let Some(shutdown) = shutdown {
                shutdown.finish_success().expect("retire owner shutdown");
            }
            let expected = match reason {
                "deadline" => "PI_JOBS_TASK_TIMEOUT",
                "owner" => "PI_JOBS_TASK_CANCELLED",
                _ => "PI_JOBS_SESSION_CLOSING",
            };
            assert!(reserved, "queued native work must reserve shared capacity");
            assert!(
                matches!(&before_release, Ok(Err(error)) if error.contains(expected)),
                "{reason} must retire native admission while the peer lane is held: {before_release:?}"
            );
            assert!(joined.is_err());
            assert_rejected_admission(&session, root.path(), &probe, baseline_starting);
        }
    }

    #[test]
    fn native_capacity_refusal_does_not_wait_for_the_lifecycle_lane() {
        let _guard = super::super::process_test_guard();
        let _shutdown_isolation = super::super::ShutdownCapacityIsolationGuard::acquire();
        let root = tempfile::tempdir().expect("native admission root");
        let session = owner_id();
        let admission = admit_owned_task(&session).expect("capture native admission");
        let baseline_starting = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .starting_jobs;
        // These are the same reservations held by shell admission workers.
        // Native work must fail promptly at that shared cap even when a peer
        // owns the lifecycle lane; it must not create another queued launch.
        let reservations: Vec<_> = (0..super::super::MAX_CONCURRENT_JOBS)
            .map(|_| reserve_job_slot().expect("reserve shared job capacity"))
            .collect();
        let lifecycle = lifecycle_lock().lock().expect("hold peer lifecycle lane");
        let probe = Arc::new(AdmissionProbe::default());
        let worker_probe = Arc::clone(&probe);
        let worker_root = root.path().to_path_buf();
        let owner = AgentCx::for_request();
        let (completed, completion) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let restricted = asupersync::Cx::for_request().restrict::<asupersync::cx::cap::None>();
            let _caller = restricted.set_current_restricted();
            let result = super::spawn_owned_task(
                admission,
                "over-capacity task",
                owner,
                Duration::from_secs(30),
                Some(&worker_root),
                privacy(),
                QueuedWork(worker_probe),
            )
            .map(|snapshot| snapshot.id)
            .map_err(|error| error.to_string());
            let _ = completed.send(result.clone());
            result
        });
        let before_release = completion.recv_timeout(Duration::from_secs(3));
        drop(lifecycle);
        let joined = worker.join().expect("over-capacity native admission");
        if let Ok(id) = &joined {
            let _ = super::super::cancel(&session, id);
        }
        drop(reservations);
        assert!(
            matches!(&before_release, Ok(Err(error)) if error.contains("PI_JOBS_AT_CAPACITY")),
            "capacity refusal must not wait for a peer's lifecycle lane: {before_release:?}"
        );
        assert!(joined.is_err());
        assert_rejected_admission(&session, root.path(), &probe, baseline_starting);

        let next = spawn_owned_task(
            &session,
            "later task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            async { Ok(output("capacity recovered")) },
        )
        .expect("capacity available after queued rejection");
        assert_eq!(settle(&session, &next.id).status, "exited");
    }

    #[test]
    fn artifact_contention_respects_native_owner_cancellation_and_original_deadline() {
        let _guard = super::super::process_test_guard();
        for cancel_owner in [false, true] {
            let root = tempfile::tempdir().expect("native artifact root");
            let directory = root.path().join("jobs");
            std::fs::create_dir_all(&directory).expect("jobs directory");
            let holder = super::super::acquire_artifact_budget_lock(&directory, || Ok(()))
                .expect("hold shared artifact budget");
            let session = owner_id();
            let worker_session = session.clone();
            let owner = AgentCx::for_request();
            let worker_owner = owner.clone();
            let worker_root = root.path().to_path_buf();
            let dropped = Arc::new(AtomicBool::new(false));
            let worker_dropped = Arc::clone(&dropped);
            let baseline_starting = super::super::registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .starting_jobs;
            let (completed, completion) = std::sync::mpsc::sync_channel(1);
            let worker = std::thread::spawn(move || {
                // The invoking thread retains live ambient authority. Only
                // the explicitly captured task owner may cancel admission.
                let _caller = asupersync::Cx::for_request().set_current_restricted();
                let result = spawn_owned_task(
                    &worker_session,
                    "contended task",
                    worker_owner,
                    if cancel_owner {
                        Duration::from_secs(30)
                    } else {
                        Duration::from_millis(40)
                    },
                    Some(&worker_root),
                    privacy(),
                    PendingDrop {
                        dropped: worker_dropped,
                        restricted_drop: None,
                    },
                )
                .map(|snapshot| snapshot.id)
                .map_err(|error| error.to_string());
                let _ = completed.send(result.clone());
                result
            });
            let mut reserved = !cancel_owner;
            if cancel_owner {
                let observe_deadline = Instant::now() + Duration::from_secs(3);
                while !worker.is_finished() && Instant::now() < observe_deadline {
                    reserved = super::super::registry()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .starting_jobs
                        > baseline_starting;
                    if reserved {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                owner.cancel_with(
                    asupersync::types::CancelKind::User,
                    Some("cancel captured task owner behind a peer lock"),
                );
            }
            let before_release = completion.recv_timeout(Duration::from_secs(3));
            // A regressed blocking lock is released before any assertion, so
            // a failure cannot leave a worker stuck in the test process.
            drop(holder);
            let joined = worker.join().expect("native artifact admission");
            assert!(
                reserved,
                "task must reach its reservation before cancellation"
            );
            let expected = if cancel_owner {
                "PI_JOBS_TASK_CANCELLED"
            } else {
                "PI_JOBS_TASK_TIMEOUT"
            };
            assert!(
                matches!(&before_release, Ok(Err(error)) if error.contains(expected)),
                "task must refuse admission before the peer releases its lock: {before_release:?}"
            );
            assert!(joined.is_err());
            assert!(
                dropped.load(Ordering::Acquire),
                "refusal must retire owned work"
            );
            assert!(super::super::list(&session).expect("owner jobs").is_empty());
            assert!(super::super::take_completion_notices(&session).is_empty());
            assert!(!super::super::has_pending_work(&session).expect("owner admission"));
            assert_eq!(
                super::super::registry()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .starting_jobs,
                baseline_starting
            );

            let next = spawn_owned_task(
                &session,
                "later task",
                AgentCx::for_request(),
                Duration::from_secs(30),
                Some(root.path()),
                privacy(),
                async { Ok(output("later task result")) },
            )
            .expect("subsequent task admission");
            let completed = settle(&session, &next.id);
            assert_eq!(completed.status, "exited");
            assert!(completed.output_tail.contains("later task result"));
        }
    }

    #[test]
    fn task_returns_before_completion_and_retains_structured_result_for_its_owner() {
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("artifact root"); // ubs:ignore isolated artifact directory is required fixture setup
        let owner = owner_id();
        let (release, ready) = futures::channel::oneshot::channel::<()>();
        let started = spawn_owned_task(
            &owner,
            "test task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            async move {
                // ubs:ignore fixture launch must succeed before testing retained results
                ready
                    .await
                    .map_err(|_| Error::tool("test", "gate disconnected"))?;
                Ok(output("native result"))
            },
        )
        .expect("start task"); // ubs:ignore fixture launch failure invalidates this result-retention regression
        assert_eq!(started.status, "running"); // ubs:ignore assert immediate admission before the gated future completes
        assert_eq!(started.schema, TASK_SCHEMA); // ubs:ignore assert native task schema rather than shell-job schema
        assert!(started.pid.is_none()); // ubs:ignore native futures must not claim a process ID
        assert!(super::super::wait("foreign-owner", &started.id, Duration::ZERO).is_err()); // ubs:ignore assert cross-session wait is denied
        assert!(super::super::cancel("foreign-owner", &started.id).is_err()); // ubs:ignore assert cross-session cancellation is denied
        assert!(
            super::super::list("foreign-owner")
                .expect("foreign list")
                .is_empty()
        ); // ubs:ignore foreign-owner listing must succeed without exposing the task
        release.send(()).expect("release task"); // ubs:ignore a live fixture receiver is required to release the gated task
        let settled = settle(&owner, &started.id);
        assert_eq!(settled.status, "exited"); // ubs:ignore assert successful terminal publication
        let result = settled.result.as_ref().expect("native result retained"); // ubs:ignore retained native result is the behavior under test
        assert!(!result.is_error); // ubs:ignore assert the successful future stays successful
        assert_eq!(result.details, Some(json!({"answer":42,"items":[1,2,3]}))); // ubs:ignore assert structured details survive background execution
        let artifact: ToolOutput =
            serde_json::from_slice(&std::fs::read(&settled.artifact_path).expect("artifact"))
                .expect("complete native JSON"); // ubs:ignore fixture artifact must contain complete native JSON
        assert_eq!(artifact.details, result.details); // ubs:ignore assert artifact and retained-result consistency
        assert_eq!(super::super::take_completion_notices(&owner).len(), 1); // ubs:ignore assert exactly one owner notice
        assert!(super::super::take_completion_notices("foreign-owner").is_empty()); // ubs:ignore assert completion does not leak to another session
    }

    #[test]
    fn cancelling_a_quiet_task_drops_its_future_before_terminal_publication() {
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("artifact root"); // ubs:ignore cancellation fixture requires isolated artifacts
        let owner = owner_id();
        let dropped = Arc::new(AtomicBool::new(false));
        let started = spawn_owned_task(
            &owner,
            "quiet task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            PendingDrop {
                dropped: Arc::clone(&dropped),
                restricted_drop: None,
            },
        )
        .expect("start task"); // ubs:ignore pending-future fixture must launch before cancellation
        let settled = super::super::cancel(&owner, &started.id).expect("cancel task"); // ubs:ignore native cancellation must complete in this regression
        assert_eq!(settled.status, "killed"); // ubs:ignore assert cancellation terminal state
        assert!(
            dropped.load(Ordering::Acquire),
            "future cleanup precedes completed cancellation"
        ); // ubs:ignore assert cleanup happens before cancellation is observable
        assert!(
            settled
                .result
                .as_ref()
                .expect("cancellation result")
                .is_error
        ); // ubs:ignore assert cancellation retains an error result
        let artifact: ToolOutput =
            serde_json::from_slice(&std::fs::read(&settled.artifact_path).expect("artifact"))
                .expect("cancelled JSON"); // ubs:ignore cancellation artifact must remain valid complete JSON
        assert!(artifact.is_error); // ubs:ignore assert cancellation artifact agrees with terminal state
        assert!(settled.output_tail.contains("CANCELLED")); // ubs:ignore assert tail reports cancellation
    }

    #[test]
    fn owned_progress_requires_a_live_matching_owner_and_stops_at_cancellation() {
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("artifact root"); // ubs:ignore isolated artifacts are required for this progress-fence fixture
        let owner = owner_id();
        let started = spawn_owned_task(
            &owner,
            "progress task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            futures::future::pending(),
        )
        .expect("start task"); // ubs:ignore a live owned task is required to exercise the progress boundary
        let value = with_owned_task_progress(&owner, &started.id, || {
            Ok((42, Some("screened turn progress".to_string())))
        })
        .expect("live progress"); // ubs:ignore the live matching owner must be admitted
        assert_eq!(value, 42); // ubs:ignore assert the commit value is returned to the caller
        let notices = super::super::take_completion_notices(&owner);
        assert_eq!(notices.len(), 1); // ubs:ignore successful progress must enqueue exactly one notice
        assert!(
            serde_json::to_string(&notices)
                .expect("notices")
                .contains("screened turn progress")
        ); // ubs:ignore verify the screened notice reaches its owner

        for (scope, id) in [
            ("foreign-owner", started.id.as_str()),
            (owner.as_str(), "missing-task"),
        ] {
            let mut called = false;
            let error = with_owned_task_progress(scope, id, || {
                called = true;
                Ok(((), Some("forbidden progress marker".to_string())))
            })
            .expect_err("foreign or missing task"); // ubs:ignore unknown and foreign tasks must reject the callback
            assert!(!called); // ubs:ignore rejected ownership must never mutate private task state
            let message = error.to_string();
            assert!(message.contains("PI_JOBS_TASK_STOPPED")); // ubs:ignore all unavailable tasks use the same non-disclosing error
            assert!(!message.contains(&started.id) && !message.contains(&owner)); // ubs:ignore ownership errors must not expose another task's metadata
        }

        let _cancelling =
            super::super::request_cancel(&owner, &started.id).expect("request cancellation"); // ubs:ignore install the real cancellation fence before checking further progress
        let mut called = false;
        let error = with_owned_task_progress(&owner, &started.id, || {
            called = true;
            Ok(((), Some("forbidden progress marker".to_string())))
        })
        .expect_err("cancelled task"); // ubs:ignore cancellation must win whether or not the monitor has already settled
        assert!(!called); // ubs:ignore cancelled work cannot enqueue another turn or publish a result
        assert!(error.to_string().contains("PI_JOBS_TASK_STOPPED")); // ubs:ignore verify the named stopped-task error
        assert_eq!(settle(&owner, &started.id).status, "killed"); // ubs:ignore the fixture's pending task must retire after cancellation
        let notices = super::super::take_completion_notices(&owner);
        assert!(
            !serde_json::to_string(&notices)
                .expect("notices")
                .contains("forbidden progress marker")
        ); // ubs:ignore rejected callbacks must not deliver their notices
    }

    #[test]
    #[allow(clippy::significant_drop_tightening)]
    fn owner_shutdown_timeout_still_cancels_native_work_and_fences_progress() {
        let _guard = super::super::process_test_guard();
        let _shutdown_isolation = super::super::ShutdownCapacityIsolationGuard::acquire();
        let root = tempfile::tempdir().expect("artifact root");
        let owner = owner_id();
        let dropped = Arc::new(AtomicBool::new(false));
        let started = spawn_owned_task(
            &owner,
            "shutdown progress task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            PendingDrop {
                dropped: Arc::clone(&dropped),
                restricted_drop: None,
            },
        )
        .expect("start task");
        // An unrelated stalled spawn can own this lane. The existing task's
        // monitor must receive cancellation even when shutdown cannot enter it.
        let lifecycle = super::super::lifecycle_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let shutdown_error =
            super::super::request_session_shutdown_with_timeout(&owner, Duration::ZERO).err();
        let mut called = false;
        let progress = with_owned_task_progress(&owner, &started.id, || {
            called = true;
            Ok(((), Some("late shutdown progress".to_string())))
        });
        let observed = super::super::wait(&owner, &started.id, Duration::from_secs(10))
            .expect("observe task while lifecycle remains held");
        let retired_before_release = dropped.load(Ordering::Acquire);
        let admission_fenced = super::super::ensure_session_accepting_jobs(&owner).is_err();
        drop(lifecycle);
        // Keep this regression isolated even when the cancellation mutation
        // leaves work running until the observation deadline.
        if observed.status == "running" {
            super::super::cancel(&owner, &started.id).expect("retire unfinished fixture");
        }
        super::super::ensure_session_accepting_jobs(&owner)
            .expect("reconcile failed shutdown after settlement");
        let notices = super::super::take_completion_notices(&owner);

        let error = shutdown_error.expect("held lifecycle must reject the shutdown snapshot");
        assert!(
            error
                .to_string()
                .contains("PI_JOBS_SESSION_SHUTDOWN_LOCK_TIMEOUT")
        );
        assert!(!called, "shutdown must fence progress side effects");
        assert!(
            progress
                .expect_err("closing owner")
                .to_string()
                .contains("PI_JOBS_TASK_STOPPED")
        );
        assert!(
            admission_fenced,
            "blocked shutdown must keep admission closed"
        );
        assert_eq!(observed.status, "killed");
        assert!(
            retired_before_release,
            "the task must retire without acquiring lifecycle"
        );
        assert!(
            observed
                .result
                .expect("terminal cancellation result")
                .is_error
        );
        assert!(
            super::super::take_completion_notices(&owner).is_empty(),
            "terminal notices are delivered once"
        );
        assert_eq!(
            notices.len(),
            1,
            "cancelled work publishes one terminal notice"
        );
        assert!(
            !serde_json::to_string(&notices)
                .expect("notices")
                .contains("late shutdown progress")
        );
    }

    #[test]
    fn ready_after_deadline_cannot_be_published_as_success() {
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("artifact root"); // ubs:ignore timeout fixture requires isolated artifacts
        let owner = owner_id();
        let started = spawn_owned_task(
            &owner,
            "late task",
            AgentCx::for_request(),
            Duration::from_millis(300),
            Some(root.path()),
            privacy(),
            async {
                // ubs:ignore fixture must launch before exercising a late-ready outcome
                std::thread::sleep(Duration::from_millis(600));
                Ok(output("late success must be discarded"))
            },
        )
        .expect("start task"); // ubs:ignore late-ready fixture launch is required setup
        let settled = settle(&owner, &started.id);
        assert_eq!(settled.status, "timedOut"); // ubs:ignore assert the deadline wins over late readiness
        assert!(settled.result.as_ref().expect("timeout result").is_error); // ubs:ignore timeout must publish an error result
        let artifact = std::fs::read_to_string(&settled.artifact_path).expect("artifact"); // ubs:ignore read the fixture artifact to verify rejected success is absent
        assert!(!artifact.contains("late success")); // ubs:ignore assert no late success reaches durable output
        assert!(!settled.output_tail.contains("late success")); // ubs:ignore assert no late success reaches the tail
    }

    #[test]
    fn session_shutdown_cancels_owned_tasks_and_preserves_other_sessions() {
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("artifact root"); // ubs:ignore shutdown fixture requires isolated artifacts
        let first_owner = owner_id();
        let second_owner = owner_id();
        let first = spawn_owned_task(
            &first_owner,
            "first task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            futures::future::pending(),
        )
        .expect("first task"); // ubs:ignore first owner must have a live fixture task
        let second = spawn_owned_task(
            &second_owner,
            "second task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            futures::future::pending(),
        )
        .expect("second task"); // ubs:ignore second owner must have a live isolation-control task
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime"); // ubs:ignore native shutdown fixture requires its runtime
        runtime
            .block_on(super::super::kill_session(&first_owner))
            .expect("owner shutdown"); // ubs:ignore owner shutdown must complete for the isolation assertion
        assert_eq!(settle(&first_owner, &first.id).status, "killed"); // ubs:ignore assert shutdown retires its own task
        assert_eq!(
            super::super::wait(&second_owner, &second.id, Duration::ZERO)
                .expect("other owner")
                .status,
            "running"
        ); // ubs:ignore assert shutdown preserves the other owner's task
        super::super::cancel(&second_owner, &second.id).expect("second cleanup"); // ubs:ignore cleanup must retire the control task
    }

    #[test]
    fn original_owner_cancellation_is_observed_by_background_monitor() {
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("artifact root"); // ubs:ignore owner-cancellation fixture requires isolated artifacts
        let owner = owner_id();
        let context = AgentCx::for_request();
        let started = spawn_owned_task(
            &owner,
            "owner-cancel task",
            context.clone(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            futures::future::pending(),
        )
        .expect("start task"); // ubs:ignore original-context cancellation requires a live fixture task
        context.set_cancel_requested(true);
        assert_eq!(settle(&owner, &started.id).status, "killed"); // ubs:ignore assert the monitor observes original-owner cancellation
    }

    #[test]
    fn final_shutdown_refuses_admitted_and_unpublished_native_work() {
        let Ok(case) = std::env::var("PI_JOBS_FINAL_SHUTDOWN_CASE") else {
            for case in ["captured", "before_publication"] {
                super::super::tests::run_final_shutdown_fixture(
                    "jobs::host_task::tests::final_shutdown_refuses_admitted_and_unpublished_native_work",
                    case,
                );
            }
            return;
        };
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("final-shutdown task artifacts");
        let session = owner_id();
        let gate = Arc::new(super::super::tests::SpawnHookGate::default());
        let paused_gate = Arc::clone(&gate);
        let pause: Arc<dyn Fn() + Send + Sync> = Arc::new(move || paused_gate.enter_and_wait());
        let _hooks = super::super::tests::install_spawn_background_test_hooks(
            super::super::SpawnBackgroundTestHooks {
                owner_session_id: Some(session.clone()),
                after_initial_owner_check: (case == "captured").then(|| Arc::clone(&pause)),
                before_native_registry_publication: (case == "before_publication")
                    .then(|| Arc::clone(&pause)),
                ..super::super::SpawnBackgroundTestHooks::default()
            },
        );
        let polled = Arc::new(AtomicBool::new(false));
        let observed_poll = Arc::clone(&polled);
        let dropped = Arc::new(AtomicBool::new(false));
        let owned_drop = PendingDrop {
            dropped: Arc::clone(&dropped),
            restricted_drop: None,
        };
        let task_session = session.clone();
        let artifact_root = root.path().to_path_buf();
        let starter = std::thread::spawn(move || {
            spawn_owned_task(
                &task_session,
                "queued final-shutdown task",
                AgentCx::for_request(),
                Duration::from_secs(30),
                Some(&artifact_root),
                privacy(),
                async move {
                    let _owned_drop = owned_drop;
                    observed_poll.store(true, Ordering::Release);
                    Ok(output("work after final shutdown is forbidden"))
                },
            )
        });
        gate.wait_until_entered();
        let shutdown = std::thread::spawn(super::super::shutdown_all);
        let fenced_before_release = super::super::tests::observe_final_shutdown_fence();
        gate.release();
        let result = starter.join().expect("paused native starter");
        shutdown.join().expect("final shutdown worker");
        if let Ok(snapshot) = &result {
            let _ = super::super::cancel(&session, &snapshot.id);
        }
        assert!(
            fenced_before_release,
            "shutdown must fence before waiting for lifecycle"
        );
        gate.assert_not_timed_out();
        let error = result.expect_err("final shutdown must refuse queued native work");
        assert!(
            error.to_string().contains("PI_JOBS_SHUTTING_DOWN"),
            "{error}"
        );
        assert!(
            !polled.load(Ordering::Acquire),
            "rejected future must never run"
        );
        assert!(
            dropped.load(Ordering::Acquire),
            "rejection must retire owned work"
        );
        assert!(super::super::list(&session).expect("owner jobs").is_empty());
        assert!(super::super::take_completion_notices(&session).is_empty());
        let reg = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(reg.starting_jobs, 0);
        assert!(reg.owner_spawns_in_flight.is_empty());
        drop(reg);
        let error = admit_owned_task("new-native-owner-after-shutdown")
            .err()
            .expect("new native admission must remain closed");
        assert!(error.to_string().contains("PI_JOBS_SHUTTING_DOWN"));
        super::super::tests::record_final_shutdown_fixture_completion();
    }

    #[test]
    fn shutdown_generation_fences_a_task_waiting_to_enter_admission() {
        struct RestoreHooks;
        impl Drop for RestoreHooks {
            fn drop(&mut self) {
                *crate::jobs::spawn_background_test_hooks()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    crate::jobs::SpawnBackgroundTestHooks::default();
            }
        }
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("artifact root"); // ubs:ignore admission-race fixture requires isolated artifacts
        let owner = owner_id();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = Arc::new(Mutex::new(release_rx));
        *crate::jobs::spawn_background_test_hooks()
            .lock()
            .expect("hooks") = crate::jobs::SpawnBackgroundTestHooks {
            // ubs:ignore serialized test hook installation must succeed
            owner_session_id: Some(owner.clone()),
            after_initial_owner_check: Some(Arc::new(move || {
                entered_tx.send(()).expect("admission reached"); // ubs:ignore test must observe the paused admission seam
                release
                    .lock()
                    .expect("release gate")
                    .recv_timeout(Duration::from_secs(10))
                    .expect("release old admission"); // ubs:ignore bounded test gate must release the paused launch
            })),
            ..crate::jobs::SpawnBackgroundTestHooks::default()
        };
        let restore = RestoreHooks;
        let polled = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&polled);
        let task_owner = owner.clone();
        let artifact_root = root.path().to_path_buf();
        let starter = std::thread::spawn(move || {
            spawn_owned_task(
                &task_owner,
                "queued task",
                AgentCx::for_request(),
                Duration::from_secs(30),
                Some(&artifact_root),
                privacy(),
                async move {
                    observed.store(true, Ordering::Release);
                    Ok(output("stale task must not run"))
                },
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("old admission paused"); // ubs:ignore test requires a proven paused admission before shutdown
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime"); // ubs:ignore generation-race fixture requires its shutdown runtime
        runtime
            .block_on(super::super::kill_session(&owner))
            .expect("shutdown before publication"); // ubs:ignore fixture must complete shutdown while admission is paused
        release_tx.send(()).expect("resume old admission"); // ubs:ignore release the old admission so its rejection can be observed
        let error = starter
            .join()
            .expect("starter joined")
            .expect_err("stale generation refused"); // ubs:ignore joined fixture launch must reject its stale generation
        assert!(error.to_string().contains("PI_JOBS_SESSION_CLOSING")); // ubs:ignore assert the named shutdown-generation error
        assert!(!polled.load(Ordering::Acquire)); // ubs:ignore assert stale work was never polled
        assert!(super::super::list(&owner).expect("owner list").is_empty()); // ubs:ignore assert refused admission leaves no registry entry
        drop(restore);
        let replacement = spawn_owned_task(
            &owner,
            "fresh task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            async { Ok(output("fresh work")) },
        )
        .expect("fresh admission after quiescence"); // ubs:ignore fixture verifies a new generation can be admitted after shutdown
        assert_eq!(settle(&owner, &replacement.id).status, "exited"); // ubs:ignore assert fresh work completes after the stale generation is refused
    }

    #[test]
    fn rejected_work_is_never_polled_and_drops_under_restricted_original_owner() {
        let _guard = super::super::process_test_guard();
        let context = {
            let restricted = asupersync::Cx::for_request().restrict::<asupersync::cx::cap::None>();
            let _scope = restricted.set_current_restricted();
            AgentCx::for_current_or_request()
        };
        let dropped = Arc::new(AtomicBool::new(false));
        let restricted_drop = Arc::new(AtomicBool::new(false));
        let owner = owner_id();
        let result = spawn_owned_task(
            &owner,
            "restricted task",
            context,
            Duration::from_secs(30),
            None,
            privacy(),
            PendingDrop {
                dropped: Arc::clone(&dropped),
                restricted_drop: Some(Arc::clone(&restricted_drop)),
            },
        );
        assert!(
            result
                .expect_err("capability denied")
                .to_string()
                .contains("PI_JOBS_TASK_CAPABILITY")
        ); // ubs:ignore assert admission refuses the restricted owner
        assert!(dropped.load(Ordering::Acquire)); // ubs:ignore assert rejected never-polled work is retired
        assert!(restricted_drop.load(Ordering::Acquire)); // ubs:ignore assert retirement uses the original restricted capabilities
        assert!(super::super::list(&owner).expect("owner list").is_empty()); // ubs:ignore assert rejected work never enters the registry
    }

    #[test]
    fn task_panic_settles_as_failure_without_exporting_panic_payload() {
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("artifact root"); // ubs:ignore panic fixture requires isolated artifacts
        let owner = owner_id();
        let started = spawn_owned_task(
            &owner,
            "panic task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            async {
                // ubs:ignore fixture must launch before triggering the deliberate panic
                panic!("private panic payload"); // ubs:ignore intentional panic fixture verifies panic retirement and result privacy
            },
        )
        .expect("start task"); // ubs:ignore panic fixture launch is required setup
        let settled = settle(&owner, &started.id);
        assert_eq!(settled.status, "failed"); // ubs:ignore assert panic settles as failure
        assert!(settled.output_tail.contains("PI_JOBS_TASK_PANIC")); // ubs:ignore assert a public named panic error is retained
        assert!(
            !serde_json::to_string(&settled)
                .expect("snapshot")
                .contains("private panic payload")
        ); // ubs:ignore serialized fixture snapshot must exclude the private panic payload
    }

    #[test]
    fn known_secrets_are_projected_across_content_details_and_artifact() {
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("artifact root"); // ubs:ignore privacy fixture requires isolated artifacts
        let owner = owner_id();
        let secret = "opaque-private-value-from-earlier-turn";
        let mut vault = crate::secrets::SecretVault::default();
        crate::secrets::obfuscate(
            secret,
            &mut vault,
            &[regex::Regex::new(secret).expect("pattern")],
        ); // ubs:ignore fixed test pattern must seed the remembered-secret fixture
        let reversible = vault.mask(secret);
        let projection =
            AuxiliaryPrivacySnapshot::with_vault(AuxiliaryPrivacy::from_settings(None), &vault);
        let started = spawn_owned_task(
            &owner,
            "private task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            projection,
            async move {
                // ubs:ignore privacy fixture must launch with its known-secret snapshot
                Ok(ToolOutput {
                    content: vec![ContentBlock::Text(TextContent::new(secret))],
                    details: Some(json!({"echo":secret})),
                    is_error: false,
                })
            },
        )
        .expect("start task"); // ubs:ignore privacy fixture launch is required setup
        let settled = settle(&owner, &started.id);
        assert_eq!(settled.status, "exited"); // ubs:ignore assert redaction preserves a valid successful result
        for text in [
            serde_json::to_string(&settled).expect("snapshot"),
            std::fs::read_to_string(&settled.artifact_path).expect("artifact"),
        ] {
            // ubs:ignore inspect both complete fixture publication surfaces
            assert!(!text.contains(secret)); // ubs:ignore assert remembered secret is absent from durable and structured output
            assert!(
                !text.contains(&reversible),
                "restorable vault identifiers cannot escape"
            ); // ubs:ignore assert reversible vault tokens cannot escape
            assert!(text.contains("<pi-secret:redacted>")); // ubs:ignore assert non-restorable redaction is present
        }
        for notice in super::super::take_completion_notices(&owner) {
            assert!(
                !serde_json::to_string(&notice)
                    .expect("notice")
                    .contains(secret)
            ); // ubs:ignore assert serialized completion notices also protect the secret
        }
    }

    #[test]
    fn oversized_results_are_withheld_without_persisting_a_partial_payload() {
        let _guard = super::super::process_test_guard();
        let root = tempfile::tempdir().expect("artifact root"); // ubs:ignore size-limit fixture requires isolated artifacts
        let owner = owner_id();
        let started = spawn_owned_task(
            &owner,
            "large task",
            AgentCx::for_request(),
            Duration::from_secs(30),
            Some(root.path()),
            privacy(),
            async {
                // ubs:ignore oversize-result fixture must reach the carrier
                Ok(output(
                    &"raw-payload-marker".repeat(MAX_TASK_RESULT_BYTES / 8),
                ))
            },
        )
        .expect("start task"); // ubs:ignore oversize fixture launch is required setup
        let settled = settle(&owner, &started.id);
        assert_eq!(settled.status, "failed"); // ubs:ignore assert an oversized result cannot be published as success
        assert!(settled.output_tail.contains("PI_JOBS_TASK_RESULT_WITHHELD")); // ubs:ignore assert the named size refusal reaches the tail
        assert!(
            !std::fs::read_to_string(&settled.artifact_path)
                .expect("artifact")
                .contains("raw-payload-marker")
        ); // ubs:ignore assert no raw prefix is persisted when the result exceeds its bound
        assert!(settled.result.expect("withheld result").is_error); // ubs:ignore assert a withheld result remains an explicit native error
    }
}
