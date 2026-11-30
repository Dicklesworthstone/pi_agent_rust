//! A session-owned pool is one native job, including its idle RPC children,
//! admission queue and ordered result manifest. Guest interpreters retain only
//! identities; no callback or borrowed host authority drives the scheduler.

use super::{
    AgentCx, AgentScope, AuxiliaryPrivacySnapshot, BTreeMap, ChildRunner, ContentBlock, Deadline,
    Error, MAX_PROMPT_BYTES, MAX_SUBAGENT_DEPTH, MAX_TURNS, Mutex, OnceLock, POLL_INTERVAL,
    PendingTurn, Result, Shared, SubagentTool, TextContent, ToolOutput, Turn, Value, VecDeque,
    WorkerState, background, check_owner, current_subagent_depth, execution, hold_results,
    optional_integer, required_text, validate_fields, workspace,
};
use crate::subagents::AgentDefinition;
use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::json;
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod exchange;

const SCHEMA: &str = "pi.subagent.pool.v1";
const MAX_POOLS: usize = 16;
const MAX_CHILDREN: u64 = 8;
const MAX_BATCH_SIZE: u64 = 8;
const MAX_ITEMS: usize = 32;
const SUMMARY_BYTES: usize = 2048;
const MAX_SNAPSHOT_BYTES: usize = 768 * 1024;
const DRAIN_SCHEMA: &str = "pi.subagent.pool.drain.v1";
const CURSOR_SCHEMA: &str = "pi.subagent.pool.cursor.v1";
const MAX_DRAIN_ITEMS: u64 = 4;

type Pool = Arc<Mutex<PoolState>>;
type ActorFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

struct Item {
    worker: usize,
    turn: u64,
}

#[allow(clippy::struct_excessive_bools)] // Independent lifecycle flags read under one lock.
struct PoolState {
    owner: String,
    hub: crate::agent_hub::SharedHub,
    id: String,
    job_id: String,
    agent: String,
    deadline: Deadline,
    max_batch_size: usize,
    yield_results: bool,
    acknowledged: bool,
    sealed: bool,
    closing: bool,
    closed: bool,
    failed: bool,
    workers: Vec<Shared>,
    items: Vec<Item>,
    dependencies: Arc<crate::agent_hub::ResultDependencies>,
    // At most one snapshot per accepted batch (plus an empty initial batch).
    // A later discovery must also protect earlier summaries in final delivery.
    privacy: Vec<AuxiliaryPrivacySnapshot>,
}

fn invalid(message: &str) -> Error {
    Error::tool("subagent", format!("PI_SUBAGENT_POOL_INPUT: {message}"))
}

fn stopped() -> Error {
    Error::tool(
        "subagent",
        "PI_SUBAGENT_POOL_STOPPED: pool is sealed, stopped or past its original deadline",
    )
}

fn registry() -> &'static Mutex<VecDeque<Pool>> {
    static POOLS: OnceLock<Mutex<VecDeque<Pool>>> = OnceLock::new();
    POOLS.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// A pool becomes retained history only after its complete initial admission.
/// Cancellation before that boundary must not consume a retained pool slot.
struct Registration(Option<Pool>);

impl Registration {
    fn commit(mut self) {
        self.0 = None;
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(pool) = self.0.take() {
            registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|candidate| !Arc::ptr_eq(candidate, &pool));
        }
    }
}

fn register(pool: Pool) -> Result<Registration> {
    let mut pools = registry().lock().map_err(|_| stopped())?;
    if pools.len() == MAX_POOLS {
        let retired = pools
            .iter()
            .position(|pool| pool.lock().is_ok_and(|state| state.closed))
            .ok_or_else(|| {
                Error::tool(
                    "subagent",
                    "PI_SUBAGENT_POOL_CAPACITY: retained pool capacity exhausted",
                )
            })?;
        // At most 32 * 128 KiB of item results per pool. Only a reaped pool
        // may be evicted; 16 retained pools therefore bound result storage.
        pools.remove(retired);
    }
    pools.push_back(Arc::clone(&pool));
    drop(pools);
    Ok(Registration(Some(pool)))
}

fn lookup(owner: &str, id: &str) -> Result<Pool> {
    let hub = crate::agent_hub::current_registry();
    registry()
        .lock()
        .map_err(|_| stopped())?
        .iter()
        .find_map(|pool| {
            let state = pool.lock().ok()?;
            (state.owner == owner && state.id == id && Arc::ptr_eq(&state.hub, &hub))
                .then(|| Arc::clone(pool))
        })
        .ok_or_else(|| {
            Error::tool(
                "subagent",
                "PI_SUBAGENT_POOL_UNKNOWN: pool is unavailable in this session",
            )
        })
}

fn tasks(input: &Value, allow_empty: bool) -> Result<Vec<String>> {
    let values = match input.get("tasks") {
        None if allow_empty => return Ok(Vec::new()),
        Some(Value::Array(values)) => values,
        _ => return Err(invalid("tasks must be an array of string assignments")),
    };
    if values.len() > MAX_ITEMS || (!allow_empty && values.is_empty()) {
        return Err(invalid(
            "tasks must contain at most 32 assignments; pool_push requires at least one",
        ));
    }
    values
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|task| {
                    !task.trim().is_empty()
                        && !task.contains('\0')
                        && task.len() <= MAX_PROMPT_BYTES
                })
                .map(str::to_string)
                .ok_or_else(|| {
                    invalid("each assignment must be nonempty text of at most 64 KiB without NUL")
                })
        })
        .collect()
}

fn worker(
    owner: &str,
    agent: &str,
    deadline: Deadline,
    max_batch_size: usize,
    yield_results: bool,
) -> Shared {
    Arc::new(Mutex::new(WorkerState {
        owner: owner.to_string(),
        hub: crate::agent_hub::current_registry(),
        id: format!("pool-member-{}", uuid::Uuid::new_v4().simple()),
        job_id: String::new(),
        hub_id: None,
        agent: agent.to_string(),
        deadline,
        emit_notices: false,
        acknowledged: false,
        started: false,
        closing: false,
        closed: false,
        failed: false,
        latest: 0,
        max_batch_size,
        yield_results,
        active_batch: false,
        queue: VecDeque::new(),
        turns: BTreeMap::new(),
        result_bytes: 0,
        context_tokens: None,
        context_window: None,
        workspace: None,
        workspace_roots: None,
    }))
}

#[allow(clippy::too_many_lines)]
async fn start(
    tool: &SubagentTool,
    input: Value,
    privacy: AuxiliaryPrivacySnapshot,
) -> Result<ToolOutput> {
    validate_fields(
        &input,
        &[
            "operation",
            "agent",
            "tasks",
            "model",
            "concurrency",
            "maxBatchSize",
            "yieldResults",
            "cwd",
            "scope",
            "timeoutSeconds",
            "isolation",
            "isoApply",
            "outputSchema",
            "schemaMode",
        ],
    )?;
    if !cfg!(any(unix, windows)) {
        return Err(Error::tool(
            "subagent",
            "PI_SUBAGENT_POOL_UNSUPPORTED: reusable pools require Unix or Windows nonblocking pipes",
        ));
    }
    let assignments = tasks(&input, true)?;
    let name = required_text(&input, "agent", 128)?.to_string();
    if name == "seance" {
        return Err(invalid(
            "historical consultation cannot become a reusable pool",
        ));
    }
    // Pool tasks are strings governed by one frozen workspace policy. The ordinary
    // batch validator instead expects workspace controls on each task object.
    let mut workspace_controls = serde_json::Map::new();
    for field in ["cwd", "isolation", "isoApply"] {
        if let Some(value) = input.get(field) {
            workspace_controls.insert(field.to_string(), value.clone());
        }
    }
    workspace::validate_request(&Value::Object(workspace_controls))?;
    let concurrency =
        usize::try_from(optional_integer(&input, "concurrency", 1, MAX_CHILDREN)?.unwrap_or(4))
            .map_err(|_| invalid("concurrency must be from 1 to 8"))?;
    let max_batch_size =
        usize::try_from(optional_integer(&input, "maxBatchSize", 1, MAX_BATCH_SIZE)?.unwrap_or(1))
            .map_err(|_| invalid("maxBatchSize must be from 1 to 8"))?;
    let yield_results = match input.get("yieldResults") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(invalid("yieldResults must be a boolean")),
    };
    if yield_results
        && (max_batch_size == 1
            || input.get("isolation").and_then(Value::as_str) == Some("worktree"))
    {
        return Err(invalid(
            "yieldResults requires maxBatchSize greater than 1 and no worktree isolation",
        ));
    }
    let timeout = optional_integer(&input, "timeoutSeconds", 1, 86_400)?;
    let scope: AgentScope = input.get("scope").map_or_else(
        || Ok(AgentScope::default()),
        |value| {
            serde_json::from_value(value.clone())
                .map_err(|_| invalid("scope must be user, project or both"))
        },
    )?;
    let owner = AgentCx::for_current_or_request();
    check_owner(&owner)?;
    if current_subagent_depth() >= MAX_SUBAGENT_DEPTH {
        return Err(invalid("maximum nested subagent depth reached"));
    }
    let deadline = tool.request_deadline(timeout)?;
    let job_deadline = Instant::now() + deadline.remaining();
    let owner_id =
        background::resolve_invocation_session(&tool.job_session_scope, &owner, deadline).await?;
    let admission = crate::jobs::admit_owned_task(&owner_id)?.with_deadline(job_deadline);
    let parent_model = tool.capture_parent_model();
    let cost_budget = tool.cost_scope.current();
    let workspace_roots = workspace::CapturedRoots::capture(&tool.workspace, privacy.clone())?;
    let mut agent = tool
        .discover(scope)?
        .remove(&name)
        .ok_or_else(|| invalid("unknown agent definition"))?;
    let schema = input.get("outputSchema").or(agent.output_schema.as_ref());
    if input
        .get("schemaMode")
        .is_some_and(|mode| mode.as_str() != Some("strict"))
        || (input.get("schemaMode").is_some() && schema.is_none())
    {
        return Err(invalid(
            "retained output contracts require a schema and strict mode; no corrective retries",
        ));
    }
    // Every member receives this same owned definition. Validate the complete
    // contract before registering the pool or publishing its carrier; the
    // existing RPC actor then validates each turn without retrying its work.
    super::output_contract::OutputContract::preflight(schema, &privacy)?;
    if let Some(schema) = input.get("outputSchema") {
        agent.output_schema = Some(schema.clone());
    }
    let selected_cwd = input
        .get("cwd")
        .and_then(Value::as_str)
        .map_or_else(|| tool.cwd.clone(), |path| tool.cwd.join(path));
    let cwd = std::fs::canonicalize(selected_cwd)
        .map_err(|error| Error::tool("subagent", format!("PI_SUBAGENT_POOL_CWD: {error}")))?;
    if !cwd.is_dir() {
        return Err(invalid("cwd must name an existing directory"));
    }
    let (model_selection, fallback_policy) =
        crate::subagents::model_selection::prepare_worker(tool, &input, &agent, &cwd, deadline)?;
    recheck_owner(tool, &owner, &owner_id, deadline).await?;
    // One immutable dirty-parent snapshot belongs to the entire launch. Each
    // actor materializes a separate worktree from it; later parent edits or a
    // sibling's first turn cannot become another member's launch baseline.
    let isolation = super::isolation::Capture::prepare(&input, &cwd, &privacy)?;
    recheck_owner(tool, &owner, &owner_id, deadline).await?;
    let workers: Vec<_> = (0..concurrency)
        .map(|_| worker(&owner_id, &name, deadline, max_batch_size, yield_results))
        .collect();
    let id = format!("pool-{}", uuid::Uuid::new_v4().simple());
    let pool = Arc::new(Mutex::new(PoolState {
        owner: owner_id.clone(),
        hub: crate::agent_hub::current_registry(),
        id: id.clone(),
        job_id: String::new(),
        agent: name,
        deadline,
        max_batch_size,
        yield_results,
        acknowledged: false,
        sealed: false,
        closing: false,
        closed: false,
        failed: false,
        workers,
        items: Vec::new(),
        dependencies: crate::agent_hub::ResultDependencies::new(Vec::new()),
        privacy: Vec::new(),
    }));
    let registration = register(Arc::clone(&pool))?;
    let children = (0..concurrency)
        .map(|_| {
            (
                ChildRunner::new(
                    cwd.clone(),
                    tool.global_dir.clone(),
                    tool.child_binary.clone(),
                    tool.role_model_spec.clone(),
                    crate::agent_hub::ChildKind::Subagent,
                    deadline,
                )
                .with_parent_model(parent_model.clone())
                .with_cost_budget(cost_budget.clone())
                .with_workspace_roots(workspace_roots.clone())
                .with_worker_model_selection(model_selection.clone())
                .with_worker_fallback_policy(fallback_policy.clone())
                .with_worker_isolation(isolation.clone()),
                agent.clone(),
            )
        })
        .collect();
    let artifacts = tool.global_dir.join("tool-output-artifacts");
    // jobs list remains available after a guest reset or lost initial ACK.
    // Its owner-scoped label carries the recoverable native pool identity.
    let label = format!("reusable subagent pool {id}");
    let launch = crate::jobs::spawn_owned_task_async(
        admission,
        &label,
        owner.clone(),
        deadline.remaining(),
        Some(&artifacts),
        privacy.clone(),
        run(Arc::clone(&pool), children, privacy.clone()),
    )
    .await?;
    let job = launch.snapshot()?;
    {
        let mut state = pool.lock().map_err(|_| stopped())?;
        state.job_id.clone_from(&job.id);
        for worker in &state.workers {
            worker
                .lock()
                .map_err(|_| stopped())?
                .job_id
                .clone_from(&job.id);
        }
    }
    // The controller cannot even start its RPC children until this complete
    // identity acknowledgment is screened and initial admission is committed.
    let output = admit(
        tool,
        &pool,
        &assignments,
        &privacy,
        &owner,
        &owner_id,
        deadline,
        true,
    )
    .await?;
    launch.publish()?;
    registration.commit();
    Ok(output)
}

async fn recheck_owner(
    tool: &SubagentTool,
    owner: &AgentCx,
    id: &str,
    deadline: Deadline,
) -> Result<()> {
    check_owner(owner)?;
    if background::resolve_session(&tool.job_session_scope, owner, deadline).await? != id {
        return Err(Error::tool(
            "subagent",
            "PI_SUBAGENT_SESSION_CHANGED: pool owner changed during the operation",
        ));
    }
    check_owner(owner)
}

struct Batch {
    base: usize,
    placements: Vec<(usize, u64)>,
    acknowledgment: ToolOutput,
}

struct WorkerLoad {
    index: usize,
    active: usize,
    latest: u64,
    available: bool,
    tokens: u64,
    window: u64,
}

impl WorkerLoad {
    fn compare(&self, other: &Self) -> std::cmp::Ordering {
        self.active
            .cmp(&other.active)
            .then_with(|| {
                if self.active == 0 {
                    // Compare exact fractions instead of converting large
                    // counters to floats. Unknown capacity uses raw tokens.
                    (u128::from(self.tokens) * u128::from(other.window))
                        .cmp(&(u128::from(other.tokens) * u128::from(self.window)))
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| self.latest.cmp(&other.latest))
            .then_with(|| self.index.cmp(&other.index))
    }
}

fn prepare_batch(
    pool: &Pool,
    count: usize,
    privacy: &AuxiliaryPrivacySnapshot,
    initial: bool,
) -> Result<Batch> {
    let (base, placements, value, policies) = {
        let state = pool.lock().map_err(|_| stopped())?;
        ensure_admission(&state, count, initial)?;
        let mut loads = state
            .workers
            .iter()
            .enumerate()
            .map(|(index, worker)| {
                let worker = worker.lock().map_err(|_| stopped())?;
                let active = worker
                    .turns
                    .values()
                    .filter(|turn| pending(turn.status))
                    .count()
                    .max(usize::from(worker.active_batch));
                Ok(WorkerLoad {
                    index,
                    active,
                    latest: worker.latest,
                    available: !worker.closed && !worker.closing,
                    // A fresh child has no conversation. Once used, missing
                    // telemetry must not masquerade as an empty context.
                    tokens: worker.context_tokens.unwrap_or(if worker.latest == 0 {
                        0
                    } else {
                        u64::MAX
                    }),
                    window: worker
                        .context_window
                        .filter(|window| *window > 0)
                        .unwrap_or(1),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut placements = Vec::with_capacity(count);
        for _ in 0..count {
            let candidate = loads
                .iter_mut()
                .filter(|load| load.available && load.latest < MAX_TURNS)
                .min_by(|left, right| left.compare(right))
                .ok_or_else(stopped)?;
            candidate.active += 1;
            candidate.latest += 1;
            placements.push((candidate.index, candidate.latest));
        }
        let mut value = manifest(&state, None, false)?;
        let ids: Vec<_> = (state.items.len() + 1..=state.items.len() + count).collect();
        let items = value
            .get_mut("items")
            .and_then(Value::as_array_mut)
            .ok_or_else(stopped)?;
        for (id, (worker, _)) in ids.iter().zip(&placements) {
            items.push(json!({"id":id, "workerIndex":worker + 1, "status":"queued", "summary":"", "resultRef":{"poolId":state.id,"itemId":id}}));
        }
        let fields = value.as_object_mut().ok_or_else(stopped)?;
        let queued = fields
            .get("queuedItems")
            .and_then(Value::as_u64)
            .ok_or_else(stopped)?;
        fields.insert("admittedItemIds".to_string(), json!(ids));
        fields.insert(
            "admittedItems".to_string(),
            json!(state.items.len() + count),
        );
        fields.insert(
            "queuedItems".to_string(),
            json!(queued + u64::try_from(count).map_err(|_| stopped())?),
        );
        (state.items.len(), placements, value, state.privacy.clone())
    };
    Ok(Batch {
        base,
        placements,
        acknowledgment: projected_snapshot_with(&value, &policies, privacy)?,
    })
}

fn ensure_admission(state: &PoolState, count: usize, initial: bool) -> Result<()> {
    if state.closed
        || state.closing
        || state.sealed
        || state.deadline.check().is_err()
        || state.acknowledged == initial
    {
        return Err(stopped());
    }
    if state.items.len().saturating_add(count) > MAX_ITEMS {
        return Err(Error::tool(
            "subagent",
            "PI_SUBAGENT_POOL_ITEM_LIMIT: pool reached its 32-item lifetime limit",
        ));
    }
    Ok(())
}

#[allow(clippy::significant_drop_tightening)] // Every member guard spans the atomic commit.
fn commit_batch(
    state: &mut PoolState,
    batch: &Batch,
    assignments: &[String],
    privacy: &AuxiliaryPrivacySnapshot,
    initial: bool,
    seal_requested: bool,
) -> Result<bool> {
    ensure_admission(state, assignments.len(), initial)?;
    if state.items.len() != batch.base {
        return Ok(false);
    }
    if batch.placements.len() != assignments.len() {
        return Err(stopped());
    }
    // The caller already holds jobs -> pool. Lock every member in index order
    // and validate every placement before publishing any item or sealing.
    let members = state.workers.clone();
    let mut workers = members
        .iter()
        .map(|worker| worker.lock().map_err(|_| stopped()))
        .collect::<Result<Vec<_>>>()?;
    let mut latest: Vec<_> = workers.iter().map(|worker| worker.latest).collect();
    for &(index, turn) in &batch.placements {
        let worker = workers.get(index).ok_or_else(stopped)?;
        let latest = latest.get_mut(index).ok_or_else(stopped)?;
        if worker.closed || worker.closing || *latest + 1 != turn {
            return Ok(false);
        }
        *latest = turn;
    }
    let mut dependencies = Vec::with_capacity(batch.placements.len());
    for ((index, id), task) in batch.placements.iter().zip(assignments) {
        // Every placement was checked above; the locked member vector is
        // unchanged throughout the winning commit.
        let worker = workers.get_mut(*index).ok_or_else(stopped)?;
        worker.latest = *id;
        let dependency = crate::agent_hub::ResultDependency::new(worker.hub_id.as_deref());
        dependencies.push(Arc::clone(&dependency));
        worker.turns.insert(
            *id,
            Turn {
                status: "queued",
                result: None,
                privacy: Some(privacy.clone()),
                dependency,
            },
        );
        worker.queue.push_back(PendingTurn {
            id: *id,
            task: task.clone(),
        }); // ubs:ignore[rust.collections.clone-in-loop] -- Only the winning atomic admission copies each distinct accepted task into its native owned queue.
        state.items.push(Item {
            worker: *index,
            turn: *id,
        });
    }
    state.dependencies.extend(dependencies);
    state.privacy.push(privacy.clone());
    state.sealed |= seal_requested;
    if initial {
        for worker in &mut workers {
            worker.acknowledged = true;
        }
        state.acknowledged = true;
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn admit(
    tool: &SubagentTool,
    pool: &Pool,
    assignments: &[String],
    privacy: &AuxiliaryPrivacySnapshot,
    owner: &AgentCx,
    owner_id: &str,
    budget: Deadline,
    initial: bool,
) -> Result<ToolOutput> {
    for _ in 0..MAX_ITEMS {
        let batch = prepare_batch(pool, assignments.len(), privacy, initial)?;
        recheck_owner(tool, owner, owner_id, budget).await?;
        let job_id = pool.lock().map_err(|_| stopped())?.job_id.clone();
        let accepted = crate::jobs::with_owned_task_progress(owner_id, &job_id, || {
            let mut state = pool.lock().map_err(|_| stopped())?;
            let accepted = commit_batch(&mut state, &batch, assignments, privacy, initial, false)?;
            Ok((accepted, None))
        })?;
        if accepted {
            return Ok(batch.acknowledgment);
        }
    }
    Err(invalid(
        "concurrent admissions exhausted the pool's item budget",
    ))
}

#[allow(clippy::too_many_lines)] // One dispatcher over every pool operation.
pub(super) async fn execute(
    tool: &SubagentTool,
    input: Value,
    privacy: AuxiliaryPrivacySnapshot,
) -> Result<ToolOutput> {
    let operation = input
        .get("operation")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("operation is required"))?;
    if operation == "pool_start" {
        return start(tool, input, privacy).await;
    }
    if operation == "pool_exchange" {
        return exchange::execute(tool, input, privacy).await;
    }
    let allowed: &[&str] = match operation {
        "pool_push" => &["operation", "poolId", "tasks"],
        "pool_finish" | "pool_status" | "pool_close" => &["operation", "poolId"],
        "pool_result" => &["operation", "poolId", "itemId"],
        "pool_wait" => &["operation", "poolId", "itemId", "timeoutMs"],
        "pool_drain" => &["operation", "poolId", "cursor", "timeoutMs", "maxItems"],
        _ => return Err(invalid("unknown pool operation")),
    };
    validate_fields(&input, allowed)?;
    let id = required_text(&input, "poolId", 128)?;
    let drain = if operation == "pool_drain" {
        Some(DrainRequest::parse(&input, id)?)
    } else {
        None
    };
    let selected = optional_integer(&input, "itemId", 1, MAX_TURNS)?;
    if operation == "pool_result" && selected.is_none() {
        return Err(invalid("pool_result requires itemId"));
    }
    let assignments = if operation == "pool_push" {
        Some(tasks(&input, false)?)
    } else {
        None
    };
    let timeout_ms = optional_integer(&input, "timeoutMs", 0, 600_000)?
        .unwrap_or_else(|| if drain.is_some() { 0 } else { 30_000 });
    let owner = AgentCx::for_current_or_request();
    check_owner(&owner)?;
    let budget = tool.cap_deadline(Deadline::for_request(
        Some(Duration::from_millis(timeout_ms + 30_000)),
        None,
    )?);
    let owner_id =
        background::resolve_invocation_session(&tool.job_session_scope, &owner, budget).await?;
    let pool = lookup(&owner_id, id)?;
    if let Some(assignments) = assignments {
        return admit(
            tool,
            &pool,
            &assignments,
            &privacy,
            &owner,
            &owner_id,
            budget,
            false,
        )
        .await;
    }
    if operation == "pool_finish" {
        return seal(tool, &pool, &privacy, &owner, &owner_id, budget).await;
    }
    if operation == "pool_close" {
        recheck_owner(tool, &owner, &owner_id, budget).await?;
        close(&pool).await?;
    }
    let started = Instant::now();
    let mut wait_admitted = false;
    // RAII: holds the DependencyHold for the wait; it is never read.
    #[allow(clippy::collection_is_never_read)]
    let mut _waiting = None;
    loop {
        recheck_owner(tool, &owner, &owner_id, budget).await?;
        if let Some(request) = &drain {
            let expired = started.elapsed() >= Duration::from_millis(timeout_ms);
            let output = drain_snapshot(&pool, request, &privacy, expired)?;
            let details = output.details.as_ref().ok_or_else(stopped)?;
            let ready = details
                .get("items")
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty())
                || details.get("done").and_then(Value::as_bool) == Some(true);
            if ready || expired {
                return Ok(output);
            }
            // Any unacknowledged result can wake a drain; a live independent
            // alternative must keep a peer wait answerable.
            if !wait_admitted {
                _waiting = hold_results(
                    result_dependencies(&pool, None)?,
                    request.acknowledged.clone(),
                    false,
                    Duration::from_millis(timeout_ms).saturating_sub(started.elapsed()),
                )?;
                wait_admitted = true;
            }
            owner
                .time()
                .sleep(
                    POLL_INTERVAL
                        .min(Duration::from_millis(timeout_ms).saturating_sub(started.elapsed())),
                )
                .await;
            continue;
        }
        let output = snapshot(&pool, selected, &privacy)?;
        let details = output.details.as_ref().ok_or_else(stopped)?;
        let waiting = if selected.is_some() {
            details
                .pointer("/item/status")
                .and_then(Value::as_str)
                .is_some_and(pending)
        } else {
            details
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| matches!(status, "open" | "draining"))
        };
        if operation != "pool_wait"
            || !waiting
            || started.elapsed() >= Duration::from_millis(timeout_ms)
        {
            return Ok(output);
        }
        // A selected item waits for its one turn. An entire pool waits for
        // every pending item. Its shared set observes new admissions before
        // their actors can start, including while this caller is asleep.
        if !wait_admitted {
            _waiting = hold_results(
                result_dependencies(&pool, selected)?,
                Vec::new(),
                true,
                Duration::from_millis(timeout_ms).saturating_sub(started.elapsed()),
            )?;
            wait_admitted = true;
        }
        owner
            .time()
            .sleep(
                POLL_INTERVAL
                    .min(Duration::from_millis(timeout_ms).saturating_sub(started.elapsed())),
            )
            .await;
    }
}

fn result_dependencies(
    pool: &Pool,
    selected: Option<u64>,
) -> Result<Arc<crate::agent_hub::ResultDependencies>> {
    let state = pool.lock().map_err(|_| stopped())?;
    let Some(selected) = selected else {
        return Ok(Arc::clone(&state.dependencies));
    };
    let mut results = Vec::new();
    for (index, item) in state.items.iter().enumerate() {
        if u64::try_from(index + 1).ok() != Some(selected) {
            continue;
        }
        let worker = state
            .workers
            .get(item.worker)
            .ok_or_else(stopped)?
            .lock()
            .map_err(|_| stopped())?;
        let turn = worker.turns.get(&item.turn).ok_or_else(stopped)?;
        if pending(turn.status) {
            results.push(Arc::clone(&turn.dependency));
        }
    }
    Ok(crate::agent_hub::ResultDependencies::new(results))
}

struct DrainRequest {
    acknowledged: Vec<u64>,
    max_items: usize,
}

impl DrainRequest {
    fn parse(input: &Value, pool_id: &str) -> Result<Self> {
        let mut acknowledged = Vec::new();
        if let Some(cursor) = input.get("cursor") {
            validate_fields(cursor, &["schema", "poolId", "itemIds"])?;
            if cursor.get("schema").and_then(Value::as_str) != Some(CURSOR_SCHEMA)
                || cursor.get("poolId").and_then(Value::as_str) != Some(pool_id)
            {
                return Err(invalid(
                    "cursor must identify this pool with the native cursor schema",
                ));
            }
            let ids = cursor
                .get("itemIds")
                .and_then(Value::as_array)
                .filter(|ids| ids.len() <= MAX_ITEMS)
                .ok_or_else(|| {
                    invalid("cursor itemIds must be a sorted array of at most 32 IDs")
                })?;
            for value in ids {
                let id = value
                    .as_u64()
                    .filter(|id| (1..=MAX_TURNS).contains(id))
                    .ok_or_else(|| invalid("cursor item IDs must be integers from 1 to 32"))?;
                if acknowledged.last().is_some_and(|previous| *previous >= id) {
                    return Err(invalid(
                        "cursor item IDs must be strictly increasing without duplicates",
                    ));
                }
                acknowledged.push(id);
            }
        }
        let max_items = usize::try_from(
            optional_integer(input, "maxItems", 1, MAX_DRAIN_ITEMS)?.unwrap_or(MAX_DRAIN_ITEMS),
        )
        .map_err(|_| invalid("maxItems must be from 1 to 4"))?;
        Ok(Self {
            acknowledged,
            max_items,
        })
    }
}

fn drain_cursor(pool_id: &str, ids: &[u64]) -> Value {
    json!({"schema":CURSOR_SCHEMA,"poolId":pool_id,"itemIds":ids})
}

/// A cursor is a caller-owned acknowledgment set, never mutable native state.
/// Later items can be returned while an earlier item is still running. Reads
/// neither seal admission nor consume results, including after cancellation.
#[allow(clippy::too_many_lines)] // One locked page build plus its projection identity checks.
fn drain_snapshot(
    pool: &Pool,
    request: &DrainRequest,
    privacy: &AuxiliaryPrivacySnapshot,
    expired: bool,
) -> Result<ToolOutput> {
    let (value, policies) = {
        let state = pool.lock().map_err(|_| stopped())?;
        let workers = state
            .workers
            .iter()
            .map(|worker| worker.lock().map_err(|_| stopped()))
            .collect::<Result<Vec<_>>>()?;
        if request
            .acknowledged
            .last()
            .is_some_and(|id| usize::try_from(*id).map_or(true, |id| id > state.items.len()))
        {
            return Err(invalid(
                "cursor acknowledges an item not admitted by this pool",
            ));
        }
        let mut settled = 0usize;
        let mut unseen = 0usize;
        let mut items = Vec::with_capacity(request.max_items);
        let mut next = request.acknowledged.clone();
        for (index, item) in state.items.iter().enumerate() {
            let id = u64::try_from(index + 1).map_err(|_| stopped())?;
            let turn = workers
                .get(item.worker)
                .ok_or_else(stopped)?
                .turns
                .get(&item.turn)
                .ok_or_else(stopped)?;
            let acknowledged = request.acknowledged.binary_search(&id).is_ok();
            if pending(turn.status) {
                if acknowledged {
                    return Err(invalid("cursor cannot acknowledge a pending item"));
                }
                continue;
            }
            if !matches!(turn.status, "completed" | "failed" | "cancelled") {
                return Err(stopped());
            }
            settled += 1;
            if !acknowledged {
                unseen += 1;
                if items.len() < request.max_items {
                    let result = turn.result.as_ref().ok_or_else(stopped)?;
                    items.push(json!({"id":id,"workerIndex":item.worker + 1,"status":turn.status,"result":result}));
                    next.push(id);
                }
            }
        }
        next.sort_unstable();
        let done = state.closed && settled == state.items.len() && next.len() == state.items.len();
        let value = json!({
            "schema":DRAIN_SCHEMA,"poolId":state.id,"jobId":state.job_id,"agent":state.agent,
            "status":status(&state,false),"sealed":state.sealed,
            "maxBatchSize":state.max_batch_size,
            "yieldResults":state.yield_results,
            "admittedItems":state.items.len(),"settledItems":settled,
            "pendingItems":state.items.len() - settled,
            "cursor":drain_cursor(&state.id,&request.acknowledged),
            "nextCursor":drain_cursor(&state.id,&next),
            "hasMore":unseen > items.len(),"done":done,
            "timedOut":expired && items.is_empty() && !done,"items":items,
            "workerWorkspaces":workers.iter().enumerate().map(|(index, worker)| json!({
                "workerIndex":index + 1, "workspace":worker.workspace, "closed":worker.closed,
                "yieldResults":worker.yield_results,
                "workspaceRoots":worker.workspace_roots,
            })).collect::<Vec<_>>(),
        });
        (value, state.privacy.clone())
    };
    project_drain_snapshot(&value, &policies, privacy)
}

fn project_drain_snapshot(
    value: &Value,
    policies: &[AuxiliaryPrivacySnapshot],
    privacy: &AuxiliaryPrivacySnapshot,
) -> Result<ToolOutput> {
    let mut details = value.clone();
    for policy in policies.iter().chain(std::iter::once(privacy)) {
        details = policy.project_json(&details)?;
    }
    let identity_preserved = [
        "schema",
        "poolId",
        "jobId",
        "agent",
        "status",
        "sealed",
        "maxBatchSize",
        "yieldResults",
        "admittedItems",
        "settledItems",
        "pendingItems",
        "cursor",
        "nextCursor",
        "hasMore",
        "done",
        "timedOut",
        "workerWorkspaces",
    ]
    .iter()
    .all(|key| value.get(key) == details.get(key));
    let results_preserved = value
        .get("items")
        .and_then(Value::as_array)
        .zip(details.get("items").and_then(Value::as_array))
        .is_some_and(|(before, after)| {
            before.len() == after.len()
                && before.iter().zip(after).all(|(before, after)| {
                    before.get("id") == after.get("id")
                        && before.get("workerIndex") == after.get("workerIndex")
                        && before.get("status") == after.get("status")
                        && before.pointer("/result/isError") == after.pointer("/result/isError")
                        && before.get("result").zip(after.get("result")).is_some_and(
                            |(before, after)| {
                                super::output_contract::preserves_typed_result(before, after)
                                    && super::isolation::preserves_result(before, after)
                            },
                        )
                        && after.get("result").is_some_and(|result| {
                            serde_json::from_value::<ToolOutput>(result.clone()).is_ok()
                        })
                })
        });
    if !identity_preserved || !results_preserved {
        return Err(Error::tool(
            "subagent",
            "PI_SUBAGENT_POOL_PRIVACY: privacy policy withheld pool drain identity",
        ));
    }
    let output = ToolOutput {
        content: vec![ContentBlock::Text(TextContent::new(
            "Pool result page. Process items before using nextCursor; reuse cursor to replay this observation. Drain does not seal or cancel the pool.",
        ))],
        details: Some(details),
        is_error: false,
    };
    if serde_json::to_vec(&output).map_err(|_| stopped())?.len() > MAX_SNAPSHOT_BYTES {
        return Err(Error::tool(
            "subagent",
            "PI_SUBAGENT_POOL_RESULT_LIMIT: projected pool drain exceeded its bounded result budget",
        ));
    }
    Ok(output)
}

async fn seal(
    tool: &SubagentTool,
    pool: &Pool,
    privacy: &AuxiliaryPrivacySnapshot,
    owner: &AgentCx,
    owner_id: &str,
    budget: Deadline,
) -> Result<ToolOutput> {
    // At most 32 nonempty pushes can win between preparations. The extra
    // iteration observes the resulting sealed or full pool without replay.
    for _ in 0..=MAX_ITEMS {
        let prepared = {
            let state = pool.lock().map_err(|_| stopped())?;
            if state.sealed || state.closed {
                None
            } else {
                let mut value = manifest(&state, None, false)?;
                let fields = value.as_object_mut().ok_or_else(stopped)?;
                fields.insert("sealed".to_string(), json!(true));
                fields.insert("status".to_string(), json!("draining"));
                Some((
                    state.job_id.clone(),
                    state.items.len(),
                    value,
                    state.privacy.clone(),
                ))
            }
        };
        let Some((job_id, revision, value, policies)) = prepared else {
            recheck_owner(tool, owner, owner_id, budget).await?;
            return snapshot(pool, None, privacy);
        };
        let acknowledgment = projected_snapshot_with(&value, &policies, privacy)?;
        recheck_owner(tool, owner, owner_id, budget).await?;
        let accepted = crate::jobs::with_owned_task_progress(owner_id, &job_id, || {
            let mut state = pool.lock().map_err(|_| stopped())?;
            if state.sealed || state.closed {
                return Ok((false, None));
            }
            if state.closing || state.deadline.check().is_err() {
                return Err(stopped());
            }
            if state.items.len() != revision {
                // A newly accepted batch also adds a privacy policy. Prepare
                // both membership and privacy again before sealing it.
                return Ok((false, None));
            }
            state.sealed = true;
            drop(state);
            Ok((true, None))
        });
        match accepted {
            Ok(true) => return Ok(acknowledgment),
            Ok(false) => {}
            Err(error) => {
                let settled = {
                    let state = pool.lock().map_err(|_| stopped())?;
                    state.sealed || state.closed
                };
                if !settled {
                    return Err(error);
                }
                recheck_owner(tool, owner, owner_id, budget).await?;
                return snapshot(pool, None, privacy);
            }
        }
    }
    Err(invalid(
        "concurrent admissions prevented sealing within the pool's item budget",
    ))
}

async fn close(pool: &Pool) -> Result<()> {
    let hub = Arc::clone(&pool.lock().map_err(|_| stopped())?.hub);
    crate::agent_hub::with_registry(hub, close_in_registry(pool)).await
}

async fn close_in_registry(pool: &Pool) -> Result<()> {
    let (owner, job_id) = {
        let mut state = pool.lock().map_err(|_| stopped())?;
        if state.closed {
            return Ok(());
        }
        state.closing = true;
        state.sealed = true;
        (state.owner.clone(), state.job_id.clone())
    };
    // No private lock may be held while entering jobs. Its cancellation await
    // returns after PoolRun drops and reaps every child, including idle ones.
    if let Err(error) = crate::jobs::cancel_async(&owner, &job_id).await {
        if pool.lock().map_err(|_| stopped())?.closed {
            return Ok(());
        }
        let settled = crate::jobs::wait_async(&owner, &job_id, Duration::from_secs(10)).await?;
        if settled.status == "running" {
            return Err(error);
        }
    }
    Ok(())
}

fn pending(status: &str) -> bool {
    matches!(status, "queued" | "running")
}

const fn status(state: &PoolState, terminal: bool) -> &'static str {
    if state.closed || terminal {
        if state.closing {
            "cancelled"
        } else if state.failed {
            "failed"
        } else {
            "completed"
        }
    } else if state.sealed {
        "draining"
    } else {
        "open"
    }
}

fn summary(result: Option<&ToolOutput>) -> String {
    let Some(result) = result else {
        return String::new();
    };
    let text = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    super::super::truncated_field(&text, SUMMARY_BYTES)
}

fn manifest(state: &PoolState, selected: Option<u64>, terminal: bool) -> Result<Value> {
    // One member must not appear to run two different turns in the same
    // snapshot if it completes a turn between reading adjacent item rows.
    // Keep the same index-ordered member locking used by batch admission.
    let workers = state
        .workers
        .iter()
        .map(|worker| worker.lock().map_err(|_| stopped()))
        .collect::<Result<Vec<_>>>()?;
    let mut items = Vec::with_capacity(state.items.len());
    let mut selected_item = None;
    let mut queued = 0;
    let mut running = 0;
    let mut completed = 0;
    let mut failed = 0;
    for (index, item) in state.items.iter().enumerate() {
        let turn = workers
            .get(item.worker)
            .ok_or_else(stopped)?
            .turns
            .get(&item.turn)
            .ok_or_else(stopped)?;
        let id = u64::try_from(index + 1).map_err(|_| stopped())?;
        match turn.status {
            "queued" => queued += 1,
            "running" => running += 1,
            "completed" => completed += 1,
            _ => failed += 1,
        }
        items.push(json!({"id":id, "workerIndex":item.worker + 1, "status":turn.status, "summary":summary(turn.result.as_ref()), "resultRef":{"poolId":state.id,"itemId":id}}));
        if selected == Some(id) {
            selected_item = Some(
                json!({"id":id, "workerIndex":item.worker + 1, "status":turn.status, "result":turn.result}),
            );
        }
    }
    let mut value = json!({
        "schema":SCHEMA, "poolId":state.id, "jobId":state.job_id, "agent":state.agent,
        "status":status(state, terminal), "sealed":state.sealed, "concurrency":state.workers.len(),
        "maxBatchSize":state.max_batch_size,
        "yieldResults":state.yield_results,
        "admittedItems":state.items.len(), "queuedItems":queued, "runningItems":running,
        "completedItems":completed, "failedItems":failed, "items":items,
        "remainingMs":u64::try_from(state.deadline.remaining().as_millis()).unwrap_or(u64::MAX),
        "workerContexts":workers.iter().enumerate().map(|(index, worker)| json!({
            "workerIndex":index + 1, "tokens":worker.context_tokens, "window":worker.context_window,
        })).collect::<Vec<_>>(),
        "workerWorkspaces":workers.iter().enumerate().map(|(index, worker)| json!({
            "workerIndex":index + 1, "workspace":worker.workspace, "closed":worker.closed,
            "yieldResults":worker.yield_results,
            "workspaceRoots":worker.workspace_roots,
        })).collect::<Vec<_>>(),
    });
    if let Some(id) = selected {
        let item = selected_item.ok_or_else(|| invalid("itemId was not admitted by this pool"))?;
        let fields = value.as_object_mut().ok_or_else(stopped)?;
        fields.insert("itemId".to_string(), json!(id));
        fields.insert("item".to_string(), item);
    }
    Ok(value)
}

fn snapshot(
    pool: &Pool,
    selected: Option<u64>,
    privacy: &AuxiliaryPrivacySnapshot,
) -> Result<ToolOutput> {
    let (value, policies) = {
        let state = pool.lock().map_err(|_| stopped())?;
        (manifest(&state, selected, false)?, state.privacy.clone())
    };
    projected_snapshot_with(&value, &policies, privacy)
}

fn projected_snapshot_with(
    value: &Value,
    policies: &[AuxiliaryPrivacySnapshot],
    privacy: &AuxiliaryPrivacySnapshot,
) -> Result<ToolOutput> {
    let mut details = value.clone();
    for policy in policies.iter().chain(std::iter::once(privacy)) {
        details = policy.project_json(&details)?;
    }
    let unchanged = [
        "schema",
        "poolId",
        "jobId",
        "agent",
        "status",
        "sealed",
        "concurrency",
        "maxBatchSize",
        "yieldResults",
        "admittedItems",
        "queuedItems",
        "runningItems",
        "completedItems",
        "failedItems",
        "itemId",
        "admittedItemIds",
        "workerContexts",
        "workerWorkspaces",
    ]
    .iter()
    .all(|key| value.get(key) == details.get(key));
    let items_preserved = value
        .get("items")
        .and_then(Value::as_array)
        .zip(details.get("items").and_then(Value::as_array))
        .is_some_and(|(before, after)| {
            before.len() == after.len()
                && before.iter().zip(after).all(|(before, after)| {
                    ["id", "workerIndex", "status", "resultRef"]
                        .iter()
                        .all(|key| before.get(key) == after.get(key))
                        && after.get("summary").is_some_and(Value::is_string)
                })
        });
    if !unchanged
        || !items_preserved
        || value.pointer("/item/id") != details.pointer("/item/id")
        || value.pointer("/item/workerIndex") != details.pointer("/item/workerIndex")
        || value.pointer("/item/status") != details.pointer("/item/status")
        || value.pointer("/item/result").is_some_and(|before| {
            details.pointer("/item/result").is_none_or(|after| {
                !super::output_contract::preserves_typed_result(before, after)
                    || !super::isolation::preserves_result(before, after)
            })
        })
    {
        return Err(Error::tool(
            "subagent",
            "PI_SUBAGENT_POOL_PRIVACY: privacy policy withheld pool protocol identity",
        ));
    }
    let state = details
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unavailable");
    let mut text = format!(
        "Reusable pool is {state}. pool_finish seals and drains admitted work; pool_close cancels it. Use pool_result with poolId/itemId for a full native result."
    );
    if let Some(blocks) = details
        .pointer("/item/result/content")
        .and_then(Value::as_array)
    {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(answer) = block.get("text").and_then(Value::as_str)
            {
                text.push('\n');
                text.push_str(answer);
            }
        }
    } else if let Some(items) = details.get("items").and_then(Value::as_array) {
        for item in items {
            let id = item.get("id").and_then(Value::as_u64).unwrap_or_default();
            let state = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unavailable");
            let summary = item
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let _ = write!(text, "\n[{id} {state}] {summary}");
        }
    }
    let output = ToolOutput {
        content: vec![ContentBlock::Text(TextContent::new(
            super::super::truncated_field(&text, 16 * 1024),
        ))],
        details: Some(details),
        // Observations must remain usable when an item failed. The carrier's
        // final aggregate separately marks failed completion for jobs.
        is_error: false,
    };
    if serde_json::to_vec(&output).map_err(|_| stopped())?.len() > MAX_SNAPSHOT_BYTES {
        return Err(Error::tool(
            "subagent",
            "PI_SUBAGENT_POOL_RESULT_LIMIT: projected pool snapshot exceeded its bounded result budget",
        ));
    }
    Ok(output)
}

/// Own the actor futures before returning the carrier future, including when
/// jobs rejects admission without ever polling it. Drop always retires actors
/// before publishing pool terminal state.
struct PoolRun {
    pool: Pool,
    actors: Option<FuturesUnordered<ActorFuture>>,
    settled: bool,
}

fn run(
    pool: Pool,
    children: Vec<(ChildRunner, AgentDefinition)>,
    privacy: AuxiliaryPrivacySnapshot,
) -> impl Future<Output = Result<ToolOutput>> + Send {
    let hub = Arc::clone(
        &pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hub,
    );
    let mut controller = PoolRun {
        pool,
        actors: Some(FuturesUnordered::new()),
        settled: false,
    };
    crate::agent_hub::with_registry(
        hub,
        async move { controller.execute(children, &privacy).await },
    )
}

impl PoolRun {
    async fn execute(
        &mut self,
        children: Vec<(ChildRunner, AgentDefinition)>,
        privacy: &AuxiliaryPrivacySnapshot,
    ) -> Result<ToolOutput> {
        let owner = AgentCx::for_current_or_request();
        loop {
            check_owner(&owner)?;
            let ready = {
                let state = self.pool.lock().map_err(|_| stopped())?;
                if state.closing || state.closed || state.deadline.check().is_err() {
                    return Err(stopped());
                }
                state.acknowledged
            };
            if ready {
                break;
            }
            owner.time().sleep(POLL_INTERVAL).await;
        }
        let workers = self.pool.lock().map_err(|_| stopped())?.workers.clone();
        for ((runner, agent), worker) in children.into_iter().zip(workers) {
            let actor = execution::worker::run(runner, agent, worker);
            self.actors
                .as_mut()
                .ok_or_else(stopped)?
                .push(Box::pin(async move {
                    // Every actor records its terminal state only after process
                    // reap. Raw child diagnostics never enter an unscreened notice.
                    let _ = actor.await;
                }));
        }
        loop {
            check_owner(&owner)?;
            if self.monitor()? {
                drop(self.actors.take());
                return self.complete(privacy);
            }
            let actors = self.actors.as_mut().ok_or_else(stopped)?;
            let next = Box::pin(actors.next());
            let time = owner.time();
            let sleep = Box::pin(time.sleep(POLL_INTERVAL));
            let _ = futures::future::select(next, sleep).await;
        }
    }

    fn monitor(&self) -> Result<bool> {
        let mut state = self.pool.lock().map_err(|_| stopped())?;
        if state.closing || state.closed || state.deadline.check().is_err() {
            return Err(stopped());
        }
        let mut all_closed = true;
        let mut failed = false;
        for worker in &state.workers {
            let mut worker = worker.lock().map_err(|_| stopped())?;
            let pending = worker.turns.values().any(|turn| pending(turn.status));
            failed |= worker.failed
                || worker
                    .turns
                    .values()
                    .any(|turn| matches!(turn.status, "failed" | "cancelled"));
            if state.sealed && !pending && !worker.active_batch {
                worker.closing = true;
            }
            all_closed &= worker.closed;
        }
        state.failed |= failed;
        if all_closed {
            state.sealed = true;
        }
        drop(state);
        Ok(all_closed)
    }

    fn complete(&mut self, privacy: &AuxiliaryPrivacySnapshot) -> Result<ToolOutput> {
        let (owner, job_id, value, policies) = {
            let state = self.pool.lock().map_err(|_| stopped())?;
            (
                state.owner.clone(),
                state.job_id.clone(),
                manifest(&state, None, true)?,
                state.privacy.clone(),
            )
        };
        let mut output = projected_snapshot_with(&value, &policies, privacy)?;
        output.is_error = output
            .details
            .as_ref()
            .and_then(|details| details.get("status"))
            .and_then(Value::as_str)
            == Some("failed");
        crate::jobs::with_owned_task_progress(&owner, &job_id, || {
            let mut state = self.pool.lock().map_err(|_| stopped())?;
            if state.closing || state.closed || state.deadline.check().is_err() {
                return Err(stopped());
            }
            state.closed = true;
            drop(state);
            Ok(((), None))
        })?;
        self.settled = true;
        Ok(output)
    }
}

impl Drop for PoolRun {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let hub = Arc::clone(
            &self
                .pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .hub,
        );
        let _hub_scope = crate::agent_hub::enter_registry(hub);
        let workers = {
            let mut state = self
                .pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closing = true;
            state.sealed = true;
            for worker in &state.workers {
                worker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .closing = true;
            }
            state.workers.clone()
        };
        drop(self.actors.take());
        for worker in workers {
            super::finish(&worker, None);
        }
        self.pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed = true;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::text_completion::AuxiliaryPrivacy;
    use crate::tools::Tool as _;
    use std::os::unix::fs::PermissionsExt as _;

    pub(super) struct Fixture {
        pub(super) root: tempfile::TempDir,
        pub(super) tool: SubagentTool,
        pub(super) owner: String,
    }

    impl Fixture {
        pub(super) fn new(script: &str) -> Self {
            Self::with_timeout(script, Duration::from_secs(60))
        }

        pub(super) fn with_timeout(script: &str, timeout: Duration) -> Self {
            let root = tempfile::tempdir().expect("pool fixture root"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Real lifecycle tests require isolated process and artifact paths.
            let global = root.path().join("global");
            std::fs::create_dir_all(global.join("agents")).expect("agent directory"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The fixture must not discover ambient agent definitions.
            std::fs::write(global.join("agents/worker.md"), "---\nname: worker\ndescription: pool fixture\ntools: []\n---\nRemember previous assignments.\n").expect("agent definition"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- This authored agent is a prerequisite of actual native tool admission.
            let binary = root.path().join("child.sh");
            std::fs::write(&binary, format!("#!/bin/sh\n{script}\n")).expect("RPC child"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Use a controlled real process rather than mock future completion.
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700))
                .expect("executable child"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The test transport must be executable.
            let owner = format!("pool-fixture-{}", uuid::Uuid::new_v4());
            let mut tool = SubagentTool::with_paths(root.path().to_path_buf(), global, binary)
                .with_timeout(timeout);
            tool.bind_job_session_scope(crate::jobs::JobSessionScope::fixed(&owner));
            Self { root, tool, owner }
        }

        pub(super) async fn call(&self, input: Value) -> Value {
            self.tool
                .execute("pool-fixture", input, None)
                .await
                .expect("native pool operation") // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Each observed handle must come from the public tool path.
                .details
                .expect("pool details") // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Structured native identity and result metadata are the tested contract.
        }

        pub(super) async fn execute_with_privacy(
            &self,
            input: Value,
            privacy: AuxiliaryPrivacySnapshot,
        ) -> Result<ToolOutput> {
            let protect = |parts: &[&str]| privacy.project_inputs(parts);
            let snapshot = || privacy.clone();
            self.tool
                .execute_with_invocation(
                    "pool-fixture-privacy",
                    input,
                    None,
                    crate::tools::ToolInvocationContext {
                        protect: &protect,
                        host: None,
                        snapshot_privacy: &snapshot,
                    },
                )
                .await
        }

        fn lookup_pool(&self, id: &str) -> Result<Pool> {
            let hub = self
                .tool
                .job_session_scope
                .agent_hub_for_session(&self.owner)?;
            let _hub_scope = crate::agent_hub::enter_registry(hub);
            lookup(&self.owner, id)
        }

        pub(super) async fn await_file(&self, name: &str) {
            let started = Instant::now();
            while !self.root.path().join(name).exists()
                && started.elapsed() < Duration::from_secs(5)
            {
                AgentCx::for_request().time().sleep(POLL_INTERVAL).await;
            }
            assert!(
                self.root.path().join(name).exists(),
                "controlled child boundary was not reached"
            ); // ubs:ignore[rust.panic.assert-macros] -- A gate proves the child is executing before cancellation or dynamic admission.
        }

        pub(super) fn release(&self) {
            std::fs::write(self.root.path().join("release"), b"continue")
                .expect("release RPC child"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- This explicit gate releases real accepted work.
        }

        pub(super) fn assert_reaped(&self) {
            let launches =
                std::fs::read_to_string(self.root.path().join("launches")).expect("child PIDs"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Independently recorded PIDs prove cleanup of each actual process.
            for pid in launches.lines() {
                let pid = pid
                    .parse::<i32>()
                    .ok()
                    .and_then(rustix::process::Pid::from_raw)
                    .expect("recorded PID"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- A malformed fixture PID invalidates lifecycle evidence.
                assert!(
                    rustix::process::test_kill_process(pid).is_err(),
                    "pool returned before reaping a member"
                ); // ubs:ignore[rust.panic.assert-macros] -- Terminal pool publication must follow real child reap.
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Ok(runtime) = asupersync::runtime::RuntimeBuilder::current_thread().build() {
                let _ = runtime.block_on(crate::jobs::kill_session(&self.owner));
            }
        }
    }

    pub(super) fn runtime() -> asupersync::runtime::Runtime {
        asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("native pool runtime") // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The actual native jobs and RPC actors run on their production executor.
    }

    pub(super) fn field(value: &Value, key: &str) -> String {
        value
            .get(key)
            .and_then(Value::as_str)
            .expect("native pool identity")
            .to_string() // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Tests must not synthesize missing returned identities.
    }

    fn native_result(value: &Value) -> &Value {
        value
            .pointer("/item/result/details/results/0")
            .expect("completed native item") // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The result must be produced by the real child, not by its admission acknowledgment.
    }

    pub(super) fn private_projection(secret: &str) -> AuxiliaryPrivacySnapshot {
        let mut vault = crate::secrets::SecretVault::default();
        let pattern = regex::Regex::new(&regex::escape(secret)).expect("controlled secret pattern"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- This literal pattern records the later-cell secret discovery.
        crate::secrets::obfuscate(secret, &mut vault, &[pattern]);
        AuxiliaryPrivacySnapshot::with_vault(AuxiliaryPrivacy::from_settings(None), &vault)
    }

    pub(super) const RPC_CHILD: &str = r#"
printf '%s\n' "$$" >> launches
memory=empty
busy=0
while IFS= read -r line; do
    id=${line#*\"id\":\"}
    id=${id%%\"*}
    case "$line" in
        *'"type":"get_state"'*)
            if [ "$busy" -eq 1 ]; then
                printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"isStreaming":false,"isCompacting":true}}\n' "$id"
                busy=0
            else
                printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"isStreaming":false,"isCompacting":false}}\n' "$id"
            fi
            ;;
        *'"type":"prompt"'*)
            if [ "$busy" -eq 1 ]; then
                printf '{"type":"response","id":"%s","command":"prompt","success":false}\n' "$id"
                continue
            fi
            printf '%s\n' "$line" >> prompts
            printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
            printf '%s\n' '{"type":"agent_start"}'
            case "$line" in
                *'Task: remember silver'*) memory=silver; printf ready > silver-running ;;
                *'Task: remember gold'*) memory=gold; printf ready > gold-running ;;
            esac
            case "$line" in
                *'Task: remember '*|*'Task: hold'*)
                    printf ready > "running-$$"
                    while [ ! -f release ]; do sleep 0.02; done
                    ;;
            esac
            printf '{"type":"agent_end","messages":[{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"%s"}]}]}\n' "$memory"
            busy=1
            ;;
    esac
done
"#;

    type IsolationTestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn isolation_git(
        root: &std::path::Path,
        args: &[&str],
    ) -> std::result::Result<String, Box<dyn std::error::Error>> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()?;
        if !output.status.success() {
            return Err(std::io::Error::other(format!(
                "Git fixture failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ))
            .into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    fn init_dirty_workspace(fixture: &Fixture) -> IsolationTestResult {
        let root = fixture.root.path();
        isolation_git(root, &["init", "-q"])?;
        isolation_git(root, &["config", "user.name", "pool fixture"])?;
        isolation_git(root, &["config", "user.email", "pool@example.test"])?;
        std::fs::write(
            root.join(".gitignore"),
            "/global/\n/child.sh\n/launches\n/*-running\n/release\n",
        )?;
        std::fs::create_dir(root.join("nested"))?;
        std::fs::write(root.join("nested/base.txt"), "committed\n")?;
        isolation_git(root, &["add", ".gitignore", "nested/base.txt"])?;
        isolation_git(root, &["commit", "-qm", "pool fixture baseline"])?;
        std::fs::write(root.join("nested/base.txt"), "staged parent\n")?;
        isolation_git(root, &["add", "nested/base.txt"])?;
        std::fs::write(root.join("nested/base.txt"), "dirty parent\n")?;
        std::fs::write(root.join("nested/untracked.txt"), "untracked parent\n")?;
        Ok(())
    }

    fn cleanup_test_workspaces(fixture: &Fixture, manifest: &Value) -> IsolationTestResult {
        // These exact paths belong to this fixture and have already been
        // verified to survive retirement. Only remove them after that assertion
        // so the test leaves no worktrees pointing at its expired TempDir.
        for row in manifest["workerWorkspaces"].as_array().expect("workspaces") {
            let workspace = &row["workspace"];
            let branch = field(workspace, "branch");
            crate::worktree_iso::drop_worktree(&crate::worktree_iso::IsoHandle {
                id: branch.clone(),
                branch,
                path: std::path::PathBuf::from(field(workspace, "worktreePath")),
                repo_root: fixture.root.path().to_path_buf(),
                baseline: field(workspace, "baseline"),
            })?;
        }
        Ok(())
    }

    const ISOLATED_RPC_CHILD: &str = r#"
set -eu
control_root=${0%/*}
printf '%s\n' "$$" >> "$control_root/launches"
memory=empty
while IFS= read -r line; do
    id=${line#*\"id\":\"}
    id=${id%%\"*}
    case "$line" in
        *'"type":"get_state"'*)
            printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"isStreaming":false,"isCompacting":false}}\n' "$id"
            ;;
        *'"type":"prompt"'*)
            printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
            printf '%s\n' '{"type":"agent_start"}'
            test "$(cat base.txt)" = 'dirty parent'
            test "$(cat untracked.txt)" = 'untracked parent'
            case "$line" in
                *'Task: remember silver'*) memory=silver ;;
                *'Task: remember gold'*) memory=gold ;;
                *'Task: hold'*) memory=partial ;;
                *'Task: extend'*) memory="$memory-next" ;;
            esac
            printf '%s\n' "$memory" > worker.txt
            case "$line" in
                *'Task: remember '*|*'Task: hold'*)
                    printf ready > "$control_root/$memory-running"
                    while [ ! -f "$control_root/release" ]; do sleep 0.02; done
                    ;;
            esac
            printf '{"type":"agent_end","messages":[{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"%s"}]}]}\n' "$memory"
            ;;
    esac
done
"#;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn isolated_pool_members_share_one_dirty_baseline_and_reuse_distinct_workspaces()
    -> IsolationTestResult {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(ISOLATED_RPC_CHILD);
        init_dirty_workspace(&fixture)?;
        let head = isolation_git(fixture.root.path(), &["rev-parse", "HEAD"])?;
        let index = std::fs::read(fixture.root.path().join(".git/index"))?;
        runtime().block_on(async {
            let started = fixture
                .call(json!({
                    "operation":"pool_start", "agent":"worker", "concurrency":2,
                    "tasks":["remember silver","remember gold"], "cwd":"nested",
                    "isolation":"worktree", "isoApply":"keep"
                }))
                .await;
            let pool = field(&started, "poolId");
            assert_eq!(started["items"][0]["workerIndex"], 1);
            assert_eq!(started["items"][1]["workerIndex"], 2);
            // Acknowledgment owns one snapshot even if a member has yet to
            // materialize it. Subsequent source edits must not leak into it.
            std::fs::write(
                fixture.root.path().join("nested/base.txt"),
                "later parent\n",
            )?;
            std::fs::write(
                fixture.root.path().join("nested/untracked.txt"),
                "later untracked\n",
            )?;
            fixture.await_file("silver-running").await;
            fixture.await_file("gold-running").await;
            let running = fixture
                .call(json!({"operation":"pool_status","poolId":pool}))
                .await;
            let workspaces = running["workerWorkspaces"]
                .as_array()
                .expect("member workspaces");
            assert_eq!(workspaces.len(), 2);
            assert_ne!(
                workspaces[0]["workspace"]["worktreePath"],
                workspaces[1]["workspace"]["worktreePath"]
            );
            assert_eq!(
                workspaces[0]["workspace"]["baseline"],
                workspaces[1]["workspace"]["baseline"]
            );
            for (index, row) in workspaces.iter().enumerate() {
                let workspace = &row["workspace"];
                assert_eq!(row["workerIndex"], index + 1);
                assert_eq!(row["closed"], false);
                assert_eq!(workspace["schema"], "pi.subagent.worker.workspace.v1");
                assert_eq!(workspace["mode"], "worktree");
                assert_eq!(workspace["applyMode"], "keep");
                assert_eq!(workspace["applied"], false);
                let path = std::path::PathBuf::from(field(workspace, "worktreePath"));
                assert_eq!(
                    workspace["cwd"],
                    json!(path.join("nested").to_string_lossy())
                );
                assert_eq!(
                    std::fs::read_to_string(path.join("nested/base.txt"))?,
                    "dirty parent\n"
                );
                assert_eq!(
                    std::fs::read_to_string(path.join("nested/untracked.txt"))?,
                    "untracked parent\n"
                );
            }
            let pushed = fixture
                .call(json!({"operation":"pool_push","poolId":pool,"tasks":["extend","extend"]}))
                .await;
            assert_eq!(pushed["items"][2]["workerIndex"], 1);
            assert_eq!(pushed["items"][3]["workerIndex"], 2);
            fixture.release();
            fixture
                .call(json!({"operation":"pool_wait","poolId":pool,"itemId":4,"timeoutMs":5000}))
                .await;
            fixture
                .call(json!({"operation":"pool_finish","poolId":pool}))
                .await;
            let completed = fixture
                .call(json!({"operation":"pool_wait","poolId":pool,"timeoutMs":5000}))
                .await;
            assert_eq!(completed["status"], "completed");
            fixture.assert_reaped();
            let mut pids = Vec::new();
            for (item, expected, worker_index) in [
                (1_u64, "silver", 1_usize),
                (2, "gold", 2),
                (3, "silver-next", 1),
                (4, "gold-next", 2),
            ] {
                let result = fixture
                    .call(json!({"operation":"pool_result","poolId":pool,"itemId":item}))
                    .await;
                assert_eq!(result["item"]["workerIndex"], worker_index);
                let native = native_result(&result);
                pids.push(native["pid"].as_u64().expect("real child PID"));
                assert_eq!(native["output"], expected);
                let workspace = &workspaces[worker_index - 1]["workspace"];
                assert_eq!(native["iso"]["worktreePath"], workspace["worktreePath"]);
                assert_eq!(native["iso"]["applyMode"], "keep");
                assert_eq!(native["iso"]["applied"], false);
                let patch = native["iso"]["patch"]
                    .as_str()
                    .expect("cumulative worker diff");
                assert!(patch.contains("nested/worker.txt"));
                assert!(patch.contains(&format!("+{expected}\n")));
                assert!(!patch.contains("nested/base.txt"));
                assert!(!patch.contains("nested/untracked.txt"));
            }
            assert_ne!(pids[0], pids[1]);
            assert_eq!(pids[0], pids[2]);
            assert_eq!(pids[1], pids[3]);
            for (index, row) in completed["workerWorkspaces"]
                .as_array()
                .expect("retired workspaces")
                .iter()
                .enumerate()
            {
                assert_eq!(row["workspace"], workspaces[index]["workspace"]);
                assert_eq!(row["closed"], true);
                assert!(std::path::Path::new(&field(&row["workspace"], "worktreePath")).is_dir());
            }
            let page = fixture
                .call(json!({"operation":"pool_drain","poolId":pool}))
                .await;
            assert_eq!(page["workerWorkspaces"], completed["workerWorkspaces"]);
            assert_eq!(page["items"][2]["workerIndex"], 1);
            assert_eq!(page["items"][3]["workerIndex"], 2);
            let hidden_identity = fixture
                .execute_with_privacy(
                    json!({"operation":"pool_status","poolId":pool}),
                    private_projection("pi-iso-"),
                )
                .await
                .expect_err("redacted workspace paths cannot remain actionable identities");
            assert!(
                hidden_identity
                    .to_string()
                    .contains("PI_SUBAGENT_POOL_PRIVACY")
            );
            let hidden_patch = fixture
                .execute_with_privacy(
                    json!({"operation":"pool_drain","poolId":pool}),
                    private_projection("worker.txt"),
                )
                .await
                .expect_err("redacted bytes cannot retain an actionable patch contract");
            assert!(
                hidden_patch
                    .to_string()
                    .contains("PI_SUBAGENT_POOL_PRIVACY")
            );
            assert_eq!(
                std::fs::read_to_string(fixture.root.path().join("nested/base.txt"))?,
                "later parent\n"
            );
            assert_eq!(
                std::fs::read_to_string(fixture.root.path().join("nested/untracked.txt"))?,
                "later untracked\n"
            );
            assert!(!fixture.root.path().join("nested/worker.txt").exists());
            assert_eq!(
                isolation_git(fixture.root.path(), &["rev-parse", "HEAD"])?,
                head
            );
            assert_eq!(
                std::fs::read(fixture.root.path().join(".git/index"))?,
                index
            );
            cleanup_test_workspaces(&fixture, &completed)?;
            Ok(())
        })
    }

    #[test]
    fn cancelled_isolated_pool_preserves_partial_work_and_its_descriptor_after_reap()
    -> IsolationTestResult {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(ISOLATED_RPC_CHILD);
        init_dirty_workspace(&fixture)?;
        runtime().block_on(async {
            let started = fixture
                .call(json!({
                    "operation":"pool_start", "agent":"worker", "concurrency":1,
                    "tasks":["hold"], "cwd":"nested", "isolation":"worktree"
                }))
                .await;
            let pool = field(&started, "poolId");
            fixture.await_file("partial-running").await;
            let running = fixture
                .call(json!({"operation":"pool_status","poolId":pool}))
                .await;
            let workspace = running["workerWorkspaces"][0]["workspace"].clone();
            let cancelled = fixture
                .call(json!({"operation":"pool_close","poolId":pool}))
                .await;
            assert_eq!(cancelled["status"], "cancelled");
            fixture.assert_reaped();
            assert_eq!(cancelled["workerWorkspaces"][0]["workspace"], workspace);
            assert_eq!(cancelled["workerWorkspaces"][0]["closed"], true);
            let path = std::path::PathBuf::from(field(&workspace, "worktreePath"));
            assert_eq!(
                std::fs::read_to_string(path.join("nested/worker.txt"))?,
                "partial\n"
            );
            assert!(!fixture.root.path().join("nested/worker.txt").exists());
            let repeated = fixture
                .call(json!({"operation":"pool_close","poolId":pool}))
                .await;
            assert_eq!(repeated["workerWorkspaces"], cancelled["workerWorkspaces"]);
            cleanup_test_workspaces(&fixture, &cancelled)?;
            Ok(())
        })
    }

    #[test]
    fn pool_isolation_refuses_non_git_and_destructive_dispositions_before_launch()
    -> IsolationTestResult {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(ISOLATED_RPC_CHILD);
        runtime().block_on(async {
            let non_git = fixture
                .tool
                .execute(
                    "non-git-pool-isolation",
                    json!({
                        "operation":"pool_start", "agent":"worker", "concurrency":1,
                        "tasks":["must not execute"], "isolation":"worktree"
                    }),
                    None,
                )
                .await
                .expect_err("an isolated pool needs a real Git source");
            assert!(non_git.to_string().contains("PI_ISO_NOT_GIT"));
            assert!(!fixture.root.path().join("launches").exists());
            assert!(crate::jobs::list(&fixture.owner)?.is_empty());
            // All subsequent refusal cases have a valid Git source, so a
            // missing repository cannot mask an ignored disposition.
            init_dirty_workspace(&fixture)?;
            let original =
                isolation_git(fixture.root.path(), &["worktree", "list", "--porcelain"])?;
            for controls in [
                json!({"isolation":"worktree","isoApply":"apply"}),
                json!({"isolation":"worktree","isoApply":"drop"}),
                json!({"isolation":"none","isoApply":"keep"}),
                json!({"isolation":"worktree","isoApply":null}),
                json!({"isolation":"copy"}),
                json!({"isolation":"worktree","outputSchema":{"type":"invalid-fixture-type"}}),
            ] {
                let mut input = json!({
                    "operation":"pool_start", "agent":"worker", "concurrency":1,
                    "tasks":["must not execute"], "cwd":"nested"
                });
                input
                    .as_object_mut()
                    .expect("request")
                    .extend(controls.as_object().expect("controls").clone());
                assert!(
                    fixture
                        .tool
                        .execute("refused-pool-isolation", input, None)
                        .await
                        .is_err()
                );
                assert!(!fixture.root.path().join("launches").exists());
                assert!(crate::jobs::list(&fixture.owner)?.is_empty());
                assert_eq!(
                    isolation_git(fixture.root.path(), &["worktree", "list", "--porcelain"])?,
                    original
                );
            }
            Ok(())
        })
    }

    #[test]
    fn pool_drains_dynamic_batches_in_order_with_one_carrier_and_one_notice() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        runtime().block_on(async {
            let started = fixture.call(json!({"operation":"pool_start","agent":"worker","concurrency":2,"tasks":["remember silver","remember gold"],"cwd":".","isolation":"none"})).await;
            let pool = field(&started, "poolId");
            let job = field(&started, "jobId");
            fixture.await_file("silver-running").await;
            fixture.await_file("gold-running").await;
            assert_eq!(crate::jobs::list(&fixture.owner).expect("owned jobs").len(), 1); // ubs:ignore[rust.panic.assert-macros,rust.panic.expect,rust.ownership.unwrap-expect] -- Multiple real members share exactly one native lifecycle carrier.
            let pushed = fixture.call(json!({"operation":"pool_push","poolId":pool,"tasks":["recall","recall"]})).await;
            assert_eq!(pushed.get("admittedItemIds"), Some(&json!([3,4]))); // ubs:ignore[rust.panic.assert-macros] -- Global pool IDs remain stable and preserve atomic batch order.
            let sealed = fixture.call(json!({"operation":"pool_finish","poolId":pool})).await;
            assert_eq!(sealed.get("status").and_then(Value::as_str), Some("draining")); // ubs:ignore[rust.panic.assert-macros] -- Finish seals admission without cancelling gated work.
            assert!(fixture.tool.execute("late-push", json!({"operation":"pool_push","poolId":pool,"tasks":["must not run"]}), None).await.is_err()); // ubs:ignore[rust.panic.assert-macros] -- Sealed pools cannot accept later assignments.
            assert!(crate::jobs::take_completion_notices(&fixture.owner).is_empty()); // ubs:ignore[rust.panic.assert-macros] -- Neither member admission nor individual turns deliver extra pool notices.
            fixture.release();
            let drained = fixture.call(json!({"operation":"pool_wait","poolId":pool,"timeoutMs":5000})).await;
            assert_eq!(drained.get("status").and_then(Value::as_str), Some("completed")); // ubs:ignore[rust.panic.assert-macros] -- All admitted work drains to a successful terminal manifest.
            fixture.assert_reaped();
            let mut results = Vec::new();
            for item in 1..=4 {
                results.push(fixture.call(json!({"operation":"pool_result","poolId":pool,"itemId":item})).await);
            }
            for (result, expected) in results.iter().zip(["silver", "gold", "silver", "gold"]) {
                assert_eq!(native_result(result).get("output").and_then(Value::as_str), Some(expected)); // ubs:ignore[rust.panic.assert-macros] -- Follow-up assignments require memory from the same warm child.
            }
            let [first, second, third, fourth]: [Value; 4] = results.try_into().expect("four admitted results"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect,rust.casts.try-into-unwrap] -- The four explicit result reads above must all remain present for native reuse assertions.
            assert_eq!(native_result(&first).get("pid"), native_result(&third).get("pid")); // ubs:ignore[rust.panic.assert-macros] -- A queued item must reuse its original member process.
            assert_eq!(native_result(&second).get("pid"), native_result(&fourth).get("pid")); // ubs:ignore[rust.panic.assert-macros] -- The second member also retains its own conversation.
            let settled = crate::jobs::wait_async(&fixture.owner, &job, Duration::from_secs(5)).await.expect("aggregate job"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The aggregate is independently readable through the ordinary jobs API.
            assert_eq!(settled.status, "exited"); // ubs:ignore[rust.panic.assert-macros] -- Drained pool completion must settle its sole carrier successfully.
            let aggregate = settled.result.expect("aggregate result").details.expect("aggregate manifest"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Completion must retain the ordered native manifest.
            assert_eq!(aggregate.get("items"), drained.get("items")); // ubs:ignore[rust.panic.assert-macros] -- Jobs and native pool reads agree on stable item ordering and outcomes.
            assert!(aggregate.pointer("/items/0/result").is_none()); // ubs:ignore[rust.panic.assert-macros] -- Aggregate completion references full results without exceeding the carrier result budget.
            assert_eq!(crate::jobs::take_completion_notices(&fixture.owner).len(), 1); // ubs:ignore[rust.panic.assert-macros] -- Exactly one owner completion is delivered for the entire pool.
        });
    }

    #[test]
    fn closing_a_full_eight_member_pool_cancels_queued_work_and_reaps_every_process() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        runtime().block_on(async {
            let started = fixture.call(json!({"operation":"pool_start","agent":"worker","concurrency":8,"tasks":vec!["hold";32]})).await;
            let pool = field(&started, "poolId");
            let since = Instant::now();
            loop {
                let status = fixture.call(json!({"operation":"pool_status","poolId":pool})).await;
                if status.get("runningItems").and_then(Value::as_u64) == Some(8) { break; }
                assert!(since.elapsed() < Duration::from_secs(5), "eight members did not start"); // ubs:ignore[rust.panic.assert-macros] -- The test must exercise all eight native children, not just queued metadata.
                AgentCx::for_request().time().sleep(POLL_INTERVAL).await;
            }
            assert_eq!(crate::jobs::list(&fixture.owner).expect("pool job").len(), 1); // ubs:ignore[rust.panic.assert-macros,rust.panic.expect,rust.ownership.unwrap-expect] -- Eight members must not consume eight carriers plus a tracking job.
            assert!(lookup("another-session", &pool).is_err()); // ubs:ignore[rust.panic.assert-macros] -- Pool identity is scoped to the originating session.
            let closed = fixture.call(json!({"operation":"pool_close","poolId":pool})).await;
            fixture.assert_reaped();
            assert_eq!(closed.get("status").and_then(Value::as_str), Some("cancelled")); // ubs:ignore[rust.panic.assert-macros] -- Close reports cancellation rather than successful drain.
            assert_eq!(closed.get("failedItems").and_then(Value::as_u64), Some(32)); // ubs:ignore[rust.panic.assert-macros] -- Active and queued items all settle before close returns.
            let selected = fixture.call(json!({"operation":"pool_result","poolId":pool,"itemId":32})).await;
            assert!(selected.pointer("/item/result").is_some_and(Value::is_object)); // ubs:ignore[rust.panic.assert-macros] -- A cancelled queued item retains an inspectable terminal error.
            let again = fixture.call(json!({"operation":"pool_close","poolId":pool})).await;
            assert_eq!(again.get("status"), closed.get("status")); // ubs:ignore[rust.panic.assert-macros] -- Closing an already reaped pool is idempotent.
        });
    }

    #[test]
    fn pool_batch_size_is_validated_frozen_and_retained_in_every_observation() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        runtime().block_on(async {
            for value in [
                Value::Null,
                json!(false),
                json!("2"),
                json!(1.5),
                json!(0),
                json!(9),
            ] {
                let error = fixture
                    .tool
                    .execute(
                        "invalid-batch-size",
                        json!({"operation":"pool_start","agent":"worker","maxBatchSize":value}),
                        None,
                    )
                    .await
                    .expect_err("invalid frozen batch size");
                assert!(error.to_string().contains("maxBatchSize"));
            }
            assert!(
                crate::jobs::list(&fixture.owner)
                    .expect("owned jobs")
                    .is_empty()
            );
            assert!(!fixture.root.path().join("launches").exists());

            let started = fixture
                .call(json!({"operation":"pool_start","agent":"worker","concurrency":2,"maxBatchSize":8}))
                .await;
            let pool = field(&started, "poolId");
            assert_eq!(started["maxBatchSize"], 8);
            assert_eq!(started["yieldResults"], false);
            let shared = fixture.lookup_pool(&pool).expect("owned native pool");
            {
                let state = shared.lock().expect("pool state");
                assert_eq!(state.max_batch_size, 8);
                for worker in &state.workers {
                    assert_eq!(worker.lock().expect("pool member").max_batch_size, 8);
                }
            }
            for operation in ["pool_push", "pool_exchange", "pool_finish", "pool_status"] {
                let error = fixture
                    .tool
                    .execute(
                        "frozen-batch-size",
                        json!({"operation":operation,"poolId":pool,"tasks":["must not execute"],"maxBatchSize":2}),
                        None,
                    )
                    .await
                    .expect_err("a control cannot change the frozen batch size");
                assert!(error.to_string().contains("maxBatchSize"));
            }
            for operation in ["pool_status", "pool_drain", "pool_exchange"] {
                let observed = fixture
                    .call(json!({"operation":operation,"poolId":pool}))
                    .await;
                assert_eq!(observed["maxBatchSize"], 8);
                assert_eq!(observed["yieldResults"], false);
                assert_eq!(observed["admittedItems"], 0);
                if operation == "pool_exchange" {
                    assert_eq!(observed["snapshot"]["maxBatchSize"], 8);
                }
            }
            let closed = fixture
                .call(json!({"operation":"pool_close","poolId":pool}))
                .await;
            assert_eq!(closed["maxBatchSize"], 8);
            let page = fixture
                .call(json!({"operation":"pool_drain","poolId":pool}))
                .await;
            assert_eq!(page["maxBatchSize"], 8);
            assert_eq!(page["done"], true);
            assert_eq!(page["nextCursor"]["itemIds"], json!([]));
            if fixture.root.path().join("launches").exists() {
                fixture.assert_reaped();
            }
        });
    }

    #[test]
    fn yield_results_is_validated_before_admission_and_frozen_in_recovery() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        runtime().block_on(async {
            for value in [Value::Null, json!(1), json!("true"), json!([]), json!({})] {
                let error = fixture
                    .tool
                    .execute(
                        "invalid-yield-control",
                        json!({"operation":"pool_start","agent":"unknown-before-discovery",
                            "maxBatchSize":2,"yieldResults":value}),
                        None,
                    )
                    .await
                    .expect_err("yieldResults requires an exact boolean");
                assert!(error.to_string().contains("yieldResults"));
            }
            for controls in [
                json!({}),
                json!({"maxBatchSize":1}),
                json!({"maxBatchSize":2,"isolation":"worktree"}),
                json!({"maxBatchSize":8,"isolation":"worktree","isoApply":"keep"}),
            ] {
                let mut input = json!({"operation":"pool_start","agent":"unknown-before-discovery",
                    "yieldResults":true});
                input
                    .as_object_mut()
                    .expect("native start object")
                    .extend(controls.as_object().expect("controlled option map").clone());
                let error = fixture
                    .tool
                    .execute("unsupported-yield-configuration", input, None)
                    .await
                    .expect_err("unsupported yield configuration");
                assert!(error.to_string().contains("yieldResults"));
            }
            assert!(
                crate::jobs::list(&fixture.owner)
                    .expect("owned jobs")
                    .is_empty()
            );
            assert!(!fixture.root.path().join("launches").exists());

            let started = fixture
                .call(json!({"operation":"pool_start","agent":"worker",
                "concurrency":2,"maxBatchSize":2,"yieldResults":true,"isolation":"none"}))
                .await;
            let pool = field(&started, "poolId");
            assert_eq!(started["yieldResults"], true);
            let shared = fixture.lookup_pool(&pool).expect("owned native pool");
            {
                let state = shared.lock().expect("pool state");
                assert!(state.yield_results);
                for member in &state.workers {
                    assert!(super::super::yield_results(member));
                }
            }
            for operation in ["pool_push", "pool_exchange", "pool_finish", "pool_status"] {
                let error = fixture
                    .tool
                    .execute(
                        "frozen-yield-configuration",
                        json!({"operation":operation,"poolId":pool,"yieldResults":false}),
                        None,
                    )
                    .await
                    .expect_err("a control cannot change the frozen yield mode");
                assert!(error.to_string().contains("yieldResults"));
            }
            for operation in [
                "pool_status",
                "pool_drain",
                "pool_exchange",
                "pool_finish",
                "pool_close",
            ] {
                let observed = fixture
                    .call(json!({"operation":operation,"poolId":pool}))
                    .await;
                assert_eq!(observed["yieldResults"], true);
                for member in observed["workerWorkspaces"]
                    .as_array()
                    .expect("member receipts")
                {
                    assert_eq!(member["yieldResults"], true);
                }
                if operation == "pool_exchange" {
                    assert_eq!(observed["snapshot"]["yieldResults"], true);
                }
            }
            let drained = fixture
                .call(json!({"operation":"pool_drain","poolId":pool}))
                .await;
            assert_eq!(drained["yieldResults"], true);
            assert_eq!(drained["done"], true);
            if fixture.root.path().join("launches").exists() {
                fixture.assert_reaped();
            }
        });
    }

    #[test]
    fn pool_handle_control_requires_the_same_live_hub_even_with_a_matching_session_id() {
        let own = Arc::new(Mutex::new(crate::agent_hub::AgentHubRegistry::default()));
        let foreign = Arc::new(Mutex::new(crate::agent_hub::AgentHubRegistry::default()));
        let owner_id = format!("same-saved-session-{}", uuid::Uuid::new_v4().simple());
        let pool_id = format!("pool-{}", uuid::Uuid::new_v4().simple());
        let (pool, _registration) = {
            let _scope = crate::agent_hub::enter_registry(Arc::clone(&own));
            let deadline = Deadline::for_request(Some(Duration::from_secs(60)), None).unwrap();
            let pool = Arc::new(Mutex::new(PoolState {
                owner: owner_id.clone(),
                hub: Arc::clone(&own),
                id: pool_id.clone(),
                job_id: "unpublished-owner-fixture".to_string(),
                agent: "reviewer".to_string(),
                deadline,
                max_batch_size: 1,
                yield_results: false,
                acknowledged: false,
                sealed: false,
                closing: false,
                closed: false,
                failed: false,
                workers: vec![worker(&owner_id, "reviewer", deadline, 1, false)],
                items: Vec::new(),
                dependencies: crate::agent_hub::ResultDependencies::new(Vec::new()),
                privacy: Vec::new(),
            }));
            let registration = register(Arc::clone(&pool)).unwrap();
            assert!(Arc::ptr_eq(&lookup(&owner_id, &pool_id).unwrap(), &pool));
            (pool, registration)
        };
        {
            let _scope = crate::agent_hub::enter_registry(Arc::clone(&foreign));
            let error = lookup(&owner_id, &pool_id)
                .err()
                .expect("another live session must not borrow the saved-session identity");
            assert!(error.to_string().contains("PI_SUBAGENT_POOL_UNKNOWN"));
            assert!(!pool.lock().unwrap().closing);
        }
        let _scope = crate::agent_hub::enter_registry(own);
        assert!(Arc::ptr_eq(&lookup(&owner_id, &pool_id).unwrap(), &pool));
    }

    #[test]
    fn all_yielded_worker_remains_busy_for_placement_and_sealed_retirement() {
        let privacy = AuxiliaryPrivacySnapshot::from_privacy(AuxiliaryPrivacy::from_settings(None));
        let deadline = Deadline::for_request(Some(Duration::from_secs(60)), None)
            .expect("bounded pool fixture");
        let busy = worker("yield-owner", "reviewer", deadline, 2, true);
        let idle = worker("yield-owner", "reviewer", deadline, 2, true);
        {
            let mut state = busy.lock().expect("busy member");
            state.acknowledged = true;
            state.started = true;
            state.active_batch = true;
            state.latest = 1;
            state.context_tokens = Some(0);
            state.context_window = Some(1000);
            state.turns.insert(
                1,
                Turn {
                    status: "completed",
                    result: Some(ToolOutput {
                        content: vec![ContentBlock::Text(TextContent::new("accepted early"))],
                        details: None,
                        is_error: false,
                    }),
                    privacy: None,
                    dependency: crate::agent_hub::ResultDependency::new(None),
                },
            );
        }
        {
            let mut state = idle.lock().expect("idle member");
            state.context_tokens = Some(900);
            state.context_window = Some(1000);
        }
        let pool = Arc::new(Mutex::new(PoolState {
            owner: "yield-owner".to_string(),
            hub: crate::agent_hub::current_registry(),
            id: "yield-pool".to_string(),
            job_id: "yield-job".to_string(),
            agent: "reviewer".to_string(),
            deadline,
            max_batch_size: 2,
            yield_results: true,
            acknowledged: true,
            sealed: false,
            closing: false,
            closed: false,
            failed: false,
            workers: vec![Arc::clone(&busy), Arc::clone(&idle)],
            items: vec![Item { worker: 0, turn: 1 }],
            dependencies: crate::agent_hub::ResultDependencies::new(Vec::new()),
            privacy: vec![privacy.clone()],
        }));
        let prepared = prepare_batch(&pool, 1, &privacy, false).expect("new work placement");
        // The lower-context member is still physically busy even though its
        // only logical result is ready. The actually idle member wins.
        assert_eq!(prepared.placements, vec![(1, 1)]);
        pool.lock().expect("pool state").sealed = true;
        let controller = PoolRun {
            pool,
            actors: Some(FuturesUnordered::new()),
            settled: false,
        };
        assert!(!controller.monitor().expect("sealed pool monitoring"));
        assert!(!busy.lock().expect("busy member").closing);
        assert!(idle.lock().expect("idle member").closing);
        super::super::finish_batch(&busy).expect("physical turn reached idle");
        assert!(!controller.monitor().expect("retirement after idle"));
        assert!(busy.lock().expect("busy member").closing);
        super::super::finish(&busy, None);
        super::super::finish(&idle, None);
        assert!(controller.monitor().expect("all physical children reaped"));
    }

    #[test]
    fn grouped_pool_preserves_item_capacity_and_cancellation_cursor_identities() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(
            r#"
printf '%s\n' "$$" >> launches
while IFS= read -r line; do
    id=${line#*\"id\":\"}
    id=${id%%\"*}
    case "$line" in
        *'"type":"get_state"'*)
            printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"isStreaming":false,"isCompacting":false}}\n' "$id"
            ;;
        *'"type":"prompt"'*)
            printf '%s\n' "$line" >> prompts
            printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
            printf '%s\n' '{"type":"agent_start"}'
            while :; do sleep 0.02; done
            ;;
    esac
done
"#,
        );
        runtime().block_on(async {
            let started = fixture
                .call(json!({"operation":"pool_start","agent":"worker","concurrency":2,"maxBatchSize":4,"tasks":vec!["hold";32]}))
                .await;
            let pool = field(&started, "poolId");
            assert_eq!(started["maxBatchSize"], 4);
            assert_eq!(
                started["admittedItemIds"]
                    .as_array()
                    .expect("item identities")
                    .len(),
                32
            );
            let since = Instant::now();
            loop {
                let observed = fixture
                    .call(json!({"operation":"pool_status","poolId":pool}))
                    .await;
                if observed["runningItems"] == 8 {
                    assert_eq!(observed["queuedItems"], 24);
                    break;
                }
                assert!(
                    since.elapsed() < Duration::from_secs(5),
                    "two grouped turns did not start"
                );
                AgentCx::for_request().time().sleep(POLL_INTERVAL).await;
            }
            assert!(lookup("another-session", &pool).is_err());
            assert!(
                fixture
                    .tool
                    .execute(
                        "grouped-over-capacity",
                        json!({"operation":"pool_push","poolId":pool,"tasks":["overflow"]}),
                        None,
                    )
                    .await
                    .is_err()
            );
            let closed = fixture
                .call(json!({"operation":"pool_close","poolId":pool}))
                .await;
            fixture.assert_reaped();
            assert_eq!(closed["admittedItems"], 32);
            assert_eq!(closed["failedItems"], 32);
            assert_eq!(closed["maxBatchSize"], 4);
            let first = fixture
                .call(json!({"operation":"pool_drain","poolId":pool,"maxItems":4}))
                .await;
            assert_eq!(first["nextCursor"]["itemIds"], json!([1, 2, 3, 4]));
            assert!(
                first["items"]
                    .as_array()
                    .expect("cancelled page")
                    .iter()
                    .all(|item| item["status"] == "cancelled")
            );
            let replay = fixture
                .call(json!({"operation":"pool_drain","poolId":pool,"cursor":first["cursor"]}))
                .await;
            assert_eq!(replay["items"], first["items"]);
            let next = fixture
                .call(json!({"operation":"pool_drain","poolId":pool,"cursor":first["nextCursor"]}))
                .await;
            assert_eq!(next["nextCursor"]["itemIds"], json!([1, 2, 3, 4, 5, 6, 7, 8]));
        });
    }

    #[test]
    fn dropping_worker_or_pool_start_during_final_ack_retires_unpublished_state() {
        let _guard = crate::jobs::process_test_guard();
        for pooled in [false, true] {
            let mut fixture = Fixture::new("touch launches\nexec sleep 30");
            let session = fixture.owner.clone();
            let (entered, ready) = futures::channel::oneshot::channel();
            let entered = Arc::new(Mutex::new(Some(entered)));
            let scope = crate::jobs::JobSessionScope::fixed(&session);
            scope.bind(Arc::new(move || {
                let pending_ack = if pooled {
                    registry()
                        .lock()
                        .expect("pool registry")
                        .iter()
                        .any(|pool| {
                            let state = pool.lock().expect("pending pool state");
                            state.owner == session && !state.job_id.is_empty()
                        })
                } else {
                    super::super::registry()
                        .lock()
                        .expect("worker registry")
                        .iter()
                        .any(|worker| {
                            let state = worker.lock().expect("pending worker state");
                            state.owner == session && !state.job_id.is_empty()
                        })
                };
                let entered = Arc::clone(&entered);
                let session = session.clone();
                Box::pin(async move {
                    if pending_ack {
                        let ack = entered.lock().expect("ack gate").take();
                        if let Some(entered) = ack {
                            let _ = entered.send(());
                        }
                        futures::future::pending::<Option<String>>().await
                    } else {
                        Some(session)
                    }
                })
            }));
            fixture.tool.bind_job_session_scope(scope);
            runtime().block_on(async {
                let owner = AgentCx::for_request();
                let request = if pooled {
                    json!({"operation":"pool_start", "agent":"worker", "concurrency":2,
                        "tasks":["must not execute"]})
                } else {
                    json!({"operation":"worker_start", "agent":"worker",
                        "task":"must not execute"})
                };
                let launch = Box::pin(owner.with_current(fixture.tool.execute(
                    "abandoned-start",
                    request,
                    None,
                )));
                let time = owner.time();
                let gate = Box::pin(futures::future::select(
                    Box::pin(ready),
                    Box::pin(time.sleep(Duration::from_secs(5))),
                ));
                let pending = match futures::future::select(launch, gate).await {
                    futures::future::Either::Right((
                        futures::future::Either::Left((Ok(()), _)),
                        pending,
                    )) => pending,
                    _ => panic!("native start did not reach its final ownership check"),
                };
                let pool = pooled.then(|| {
                    registry()
                        .lock()
                        .expect("pool registry")
                        .iter()
                        .find(|pool| pool.lock().expect("pool state").owner == fixture.owner)
                        .cloned()
                        .expect("pending pool registration")
                });
                let workers = if let Some(pool) = &pool {
                    pool.lock().expect("pending pool").workers.clone()
                } else {
                    vec![
                        super::super::registry()
                            .lock()
                            .expect("worker registry")
                            .iter()
                            .find(|worker| {
                                worker.lock().expect("worker state").owner == fixture.owner
                            })
                            .cloned()
                            .expect("pending worker registration"),
                    ]
                };
                assert!(workers.iter().all(|worker| {
                    let worker = worker.lock().expect("pending worker");
                    !worker.acknowledged && !worker.started
                }));
                drop(pending);
                let retained = if pooled {
                    registry()
                        .lock()
                        .expect("pool registry")
                        .iter()
                        .any(|pool| pool.lock().expect("pool state").owner == fixture.owner)
                } else {
                    super::super::registry()
                        .lock()
                        .expect("worker registry")
                        .iter()
                        .any(|worker| worker.lock().expect("worker state").owner == fixture.owner)
                };
                let deadline = Instant::now() + Duration::from_secs(5);
                let retired = loop {
                    if workers
                        .iter()
                        .all(|worker| worker.lock().expect("worker cleanup").closed)
                        && pool
                            .as_ref()
                            .is_none_or(|pool| pool.lock().expect("pool cleanup").closed)
                    {
                        break true;
                    }
                    if Instant::now() >= deadline {
                        break false;
                    }
                    time.sleep(POLL_INTERVAL).await;
                };
                crate::jobs::kill_session(&fixture.owner)
                    .await
                    .expect("retire test session");
                assert!(!retained, "abandoned admission consumed a retained handle");
                assert!(retired, "abandoned carrier did not retire its owned work");
                assert!(!fixture.root.path().join("launches").exists());
                assert!(
                    crate::jobs::list(&fixture.owner)
                        .expect("owned jobs")
                        .is_empty()
                );
                assert!(crate::jobs::take_completion_notices(&fixture.owner).is_empty());
            });
        }
    }

    #[test]
    fn invalid_and_over_capacity_batches_admit_no_prefix() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        runtime().block_on(async {
            let started = fixture.call(json!({"operation":"pool_start","agent":"worker","concurrency":1,"tasks":["hold"]})).await;
            let pool = field(&started, "poolId");
            for assignments in [json!(["otherwise-valid", ""]), json!(vec!["overflow";32])] {
                assert!(fixture.tool.execute("rejected-batch", json!({"operation":"pool_push","poolId":pool,"tasks":assignments}), None).await.is_err()); // ubs:ignore[rust.panic.assert-macros] -- A bad tail or lifetime overflow must reject the complete batch.
                let status = fixture.call(json!({"operation":"pool_status","poolId":pool})).await;
                assert_eq!(status.get("admittedItems").and_then(Value::as_u64), Some(1)); // ubs:ignore[rust.panic.assert-macros] -- No valid prefix was enqueued by either rejected batch.
            }
            let accepted = fixture.call(json!({"operation":"pool_push","poolId":pool,"tasks":vec!["recall";31]})).await;
            assert_eq!(accepted.get("admittedItems").and_then(Value::as_u64), Some(32)); // ubs:ignore[rust.panic.assert-macros] -- Rejected batches do not consume future admission capacity.
            assert_eq!(accepted.get("admittedItemIds").and_then(Value::as_array).map(Vec::len), Some(31)); // ubs:ignore[rust.panic.assert-macros] -- Successful admission acknowledges every item in one response.
            fixture.call(json!({"operation":"pool_close","poolId":pool})).await;
        });
    }

    #[test]
    fn privacy_refusal_of_initial_identity_starts_no_child() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        runtime().block_on(async {
            let error = execute(
                &fixture.tool,
                json!({"operation":"pool_start","agent":"worker","tasks":["must not execute"]}),
                private_projection("worker"),
            )
            .await
            .expect_err("identity withheld"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- An undisclosable handle must fail before native process launch.
            assert!(error.to_string().contains("PI_SUBAGENT_POOL_PRIVACY")); // ubs:ignore[rust.panic.assert-macros] -- Do not turn a redacted agent identity into a usable-looking acknowledgment.
            assert!(!fixture.root.path().join("launches").exists()); // ubs:ignore[rust.panic.assert-macros] -- Privacy screening precedes all child process side effects.
            assert!(
                crate::jobs::list(&fixture.owner)
                    .expect("owned jobs")
                    .iter()
                    .all(|job| job.status != "running")
            ); // ubs:ignore[rust.panic.assert-macros,rust.panic.expect,rust.ownership.unwrap-expect] -- Failed initial admission cannot leave an invisible live carrier.
        });
    }

    #[test]
    fn later_batch_privacy_protects_earlier_results_and_the_single_aggregate() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        fixture.release();
        runtime().block_on(async {
            let started = fixture.call(json!({"operation":"pool_start","agent":"worker","concurrency":1,"tasks":["remember silver"]})).await;
            let pool = field(&started, "poolId");
            let job = field(&started, "jobId");
            let before = fixture.call(json!({"operation":"pool_wait","poolId":pool,"itemId":1,"timeoutMs":5000})).await;
            assert_eq!(native_result(&before).get("output").and_then(Value::as_str), Some("silver")); // ubs:ignore[rust.panic.assert-macros] -- The first result predates the later invocation's secret discovery.
            fixture.execute_with_privacy(json!({"operation":"pool_push","poolId":pool,"tasks":["recall"]}), private_projection("silver")).await.expect("private batch admitted"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- A later accepted batch supplies its own immutable privacy snapshot.
            fixture.call(json!({"operation":"pool_finish","poolId":pool})).await;
            let settled = crate::jobs::wait_async(&fixture.owner, &job, Duration::from_secs(5)).await.expect("screened aggregate"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Aggregate delivery must use all accepted privacy snapshots.
            let encoded = serde_json::to_string(&settled.result).expect("complete aggregate JSON"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Inspect every aggregate field for a bare secret.
            assert!(!encoded.contains("silver")); // ubs:ignore[rust.panic.assert-macros] -- Later discoveries protect earlier summaries before final delivery.
            assert!(encoded.contains("<pi-secret:redacted>")); // ubs:ignore[rust.panic.assert-macros] -- Redaction must retain useful successful item results.
            let reread = fixture.call(json!({"operation":"pool_result","poolId":pool,"itemId":1})).await;
            assert!(!serde_json::to_string(&reread).expect("full protected item").contains("silver")); // ubs:ignore[rust.panic.assert-macros,rust.panic.expect,rust.ownership.unwrap-expect] -- A weaker later reader cannot recover an earlier now-known secret.
            let notice = serde_json::to_string(&crate::jobs::take_completion_notices(&fixture.owner)).expect("notice JSON"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Completion notices are an independent durable output surface.
            assert!(!notice.contains("silver")); // ubs:ignore[rust.panic.assert-macros] -- The one aggregate notice follows the same privacy floor.
        });
    }

    #[test]
    fn finish_reprojects_a_batch_that_wins_during_owner_resolution() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        fixture.release();
        runtime().block_on(async {
            let started = fixture.call(json!({"operation":"pool_start","agent":"worker","concurrency":1,"tasks":["remember silver"]})).await;
            let pool_id = field(&started, "poolId");
            fixture.call(json!({"operation":"pool_wait","poolId":pool_id,"itemId":1,"timeoutMs":5000})).await;
            let pool = fixture.lookup_pool(&pool_id).expect("native pool"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Use the same admitted native state for the controlled seal race.
            let (release, pending) = futures::channel::oneshot::channel::<()>();
            let pending = Arc::new(Mutex::new(Some(pending)));
            let owner_id = fixture.owner.clone();
            fixture.tool.job_session_scope.bind(Arc::new(move || {
                let pause = pending.lock().expect("test gate").take(); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect,rust.async.lock-unwrap] -- Poisoning this controlled gate invalidates the deterministic race fixture and must fail the test before any awaited receiver is created.
                let id = owner_id.clone();
                Box::pin(async move {
                    if let Some(pause) = pause { let _ = pause.await; }
                    Some(id)
                })
            }));
            let owner = AgentCx::for_request();
            let budget = Deadline::for_request(Some(Duration::from_secs(10)), None).expect("seal budget"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The fixture preserves a real bounded operation deadline.
            let privacy = AuxiliaryPrivacySnapshot::from_privacy(AuxiliaryPrivacy::from_settings(None));
            let mut sealing = Box::pin(seal(&fixture.tool, &pool, &privacy, &owner, &fixture.owner, budget));
            assert!(futures::poll!(&mut sealing).is_pending()); // ubs:ignore[rust.panic.assert-macros] -- Seal has prepared its old manifest and is paused before its commit fence.
            fixture.execute_with_privacy(json!({"operation":"pool_push","poolId":pool_id,"tasks":["recall"]}), private_projection("silver")).await.expect("concurrent admission"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The new batch and privacy snapshot must win before sealing.
            release.send(()).expect("resume sealing"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Release the exact owner-resolution boundary after real admission.
            let sealed = sealing.await.expect("reprojected seal").details.expect("seal manifest"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The winning finish must acknowledge the actual accepted membership.
            assert_eq!(sealed.get("admittedItems").and_then(Value::as_u64), Some(2)); // ubs:ignore[rust.panic.assert-macros] -- An older one-item manifest must not seal a larger pool.
            assert!(!serde_json::to_string(&sealed).expect("seal JSON").contains("silver")); // ubs:ignore[rust.panic.assert-macros,rust.panic.expect,rust.ownership.unwrap-expect] -- The acknowledgment must also include the concurrent batch's stricter privacy.
            fixture.call(json!({"operation":"pool_wait","poolId":pool_id,"timeoutMs":5000})).await;
            let repeated = fixture.call(json!({"operation":"pool_finish","poolId":pool_id})).await;
            assert_eq!(repeated.get("status").and_then(Value::as_str), Some("completed")); // ubs:ignore[rust.panic.assert-macros] -- Finish stays idempotent after the carrier has drained and reaped.
        });
    }

    #[test]
    fn failed_member_is_not_replaced_and_queued_items_remain_inspectable() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(
            r#"
printf '%s\n' "$$" >> launches
while IFS= read -r line; do
    id=${line#*\"id\":\"}
    id=${id%%\"*}
    case "$line" in
        *'"type":"get_state"'*)
            printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"isStreaming":false,"isCompacting":false}}\n' "$id"
            ;;
        *'"type":"prompt"'*)
            printf performed >> effects
            printf '%s\n' '{"type":"agent_end","messages":[{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"unacknowledged terminal"}]}]}'
            ;;
    esac
done
"#,
        );
        runtime().block_on(async {
            let started = fixture.call(json!({"operation":"pool_start","agent":"worker","concurrency":1,"tasks":["effect then invalid protocol","must not replay"]})).await;
            let pool = field(&started, "poolId");
            let job = field(&started, "jobId");
            let failed = fixture.call(json!({"operation":"pool_wait","poolId":pool,"timeoutMs":5000})).await;
            assert_eq!(failed.get("status").and_then(Value::as_str), Some("failed")); // ubs:ignore[rust.panic.assert-macros] -- Losing every member settles the pool without waiting for explicit finish.
            assert_eq!(failed.get("failedItems").and_then(Value::as_u64), Some(2)); // ubs:ignore[rust.panic.assert-macros] -- The uncertain active item and unexecuted queue both retain terminal failures.
            assert_eq!(std::fs::read_to_string(fixture.root.path().join("effects")).expect("effect evidence"), "performed"); // ubs:ignore[rust.panic.assert-macros,rust.panic.expect,rust.ownership.unwrap-expect] -- Ambiguous side effects must never cause a retry or replacement child.
            fixture.assert_reaped();
            let result = fixture.tool.execute("inspect-failure", json!({"operation":"pool_result","poolId":pool,"itemId":2}), None).await.expect("failed item inspection"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Failure observation is an accepted operation, not a protocol error.
            assert!(!result.is_error); // ubs:ignore[rust.panic.assert-macros] -- Callers may inspect terminal failure through normal pool_result.
            let selected = result.details.expect("selected error details"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- A failed queued item must remain addressable.
            assert!(selected.pointer("/item/result").is_some_and(Value::is_object)); // ubs:ignore[rust.panic.assert-macros] -- Failed items have concrete retained ToolOutput values.
            let settled = crate::jobs::wait_async(&fixture.owner, &job, Duration::from_secs(5)).await.expect("failed aggregate job"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The carrier independently reports failed aggregate completion.
            assert_eq!(settled.status, "failed"); // ubs:ignore[rust.panic.assert-macros] -- A failed pool must not appear successful through jobs.
        });
    }

    #[test]
    fn an_empty_pool_has_a_real_finishable_job() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        runtime().block_on(async {
            let started = fixture
                .call(json!({"operation":"pool_start","agent":"worker","concurrency":1,"tasks":[]}))
                .await;
            assert_eq!(started["maxBatchSize"], 1);
            let pool = field(&started, "poolId");
            let job = field(&started, "jobId");
            assert_eq!(started.get("admittedItemIds"), Some(&json!([]))); // ubs:ignore[rust.panic.assert-macros] -- Empty start creates identity without inventing an accepted assignment.
            let listed = crate::jobs::list(&fixture.owner).expect("recoverable pool carrier"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Native recovery must be available independently of a guest handle.
            assert!(listed.iter().any(|entry| entry.id == job
                && entry.command == format!("reusable subagent pool {pool}"))); // ubs:ignore[rust.panic.assert-macros] -- Owner-scoped jobs listing recovers both stable IDs after a lost initial acknowledgment.
            fixture
                .call(json!({"operation":"pool_finish","poolId":pool}))
                .await;
            let settled = crate::jobs::wait_async(&fixture.owner, &job, Duration::from_secs(5))
                .await
                .expect("empty aggregate"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- Empty finish still owns and settles a real native job.
            assert_eq!(settled.status, "exited"); // ubs:ignore[rust.panic.assert-macros] -- No-work drain is a successful aggregate completion.
            let manifest = settled
                .result
                .expect("empty result")
                .details
                .expect("empty manifest"); // ubs:ignore[rust.panic.expect,rust.ownership.unwrap-expect] -- The aggregate is structurally identical for zero admitted items.
            assert_eq!(manifest.get("items"), Some(&json!([]))); // ubs:ignore[rust.panic.assert-macros] -- An empty pool must not manufacture member results.
            let page = fixture
                .call(json!({"operation":"pool_drain","poolId":pool}))
                .await;
            assert_eq!(page["items"], json!([]));
            assert_eq!(page["done"], true);
            assert_eq!(page["timedOut"], false);
            if fixture.root.path().join("launches").exists() {
                fixture.assert_reaped();
            }
        });
    }

    #[test]
    fn task_batches_reject_non_strings_and_oversized_assignments() {
        for value in [
            Value::Null,
            json!({}),
            json!(["valid", 4]),
            json!(["a\0b"]),
            json!(["x".repeat(MAX_PROMPT_BYTES + 1)]),
            json!([]),
        ] {
            assert!(tasks(&json!({"tasks":value}), false).is_err()); // ubs:ignore[rust.panic.assert-macros] -- Malformed batched assignments cannot be coerced or partially accepted.
        }
        assert!(tasks(&json!({}), true).expect("empty start").is_empty()); // ubs:ignore[rust.panic.assert-macros,rust.panic.expect,rust.ownership.unwrap-expect] -- Empty start explicitly establishes a recoverable native pool identity.
    }

    #[test]
    fn pool_drain_collects_later_items_without_sealing_and_replays_explicit_cursors() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        runtime().block_on(async {
            let started = fixture.call(json!({"operation":"pool_start","agent":"worker","concurrency":2,"tasks":["hold","immediate answer"]})).await;
            let pool = field(&started, "poolId");
            fixture.call(json!({"operation":"pool_wait","poolId":pool,"itemId":2,"timeoutMs":5000})).await;
            let page = fixture.call(json!({"operation":"pool_drain","poolId":pool})).await;
            assert_eq!(page["schema"], DRAIN_SCHEMA);
            assert_eq!(page["items"].as_array().expect("page items").len(), 1);
            assert_eq!(page["items"][0]["id"], 2);
            assert_eq!(page["items"][0]["result"]["details"]["results"][0]["output"], "empty");
            assert_eq!(page["pendingItems"], 1);
            assert_eq!(page["sealed"], false);
            assert_eq!(page["done"], false);
            assert_eq!(page["timedOut"], false);
            let repeated = fixture.call(json!({"operation":"pool_drain","poolId":pool,"cursor":page["cursor"]})).await;
            assert_eq!(repeated, page);

            let acknowledged = page["nextCursor"].clone();
            let empty = fixture.call(json!({"operation":"pool_drain","poolId":pool,"cursor":acknowledged,"timeoutMs":0})).await;
            assert_eq!(empty["items"], json!([]));
            assert_eq!(empty["timedOut"], true);
            assert_eq!(empty["done"], false);
            assert_eq!(empty["nextCursor"], acknowledged);
            let pending_cursor = drain_cursor(&pool, &[1]);
            assert!(fixture.tool.execute("pending-ack",json!({"operation":"pool_drain","poolId":pool,"cursor":pending_cursor}),None).await.is_err());

            fixture.call(json!({"operation":"pool_push","poolId":pool,"tasks":["later batch"]})).await;
            let later = fixture.call(json!({"operation":"pool_drain","poolId":pool,"cursor":acknowledged,"timeoutMs":5000})).await;
            assert_eq!(later["items"][0]["id"], 3);
            assert_eq!(later["nextCursor"]["itemIds"], json!([2,3]));
            assert_eq!(later["sealed"], false);

            let protected = fixture.execute_with_privacy(json!({"operation":"pool_drain","poolId":pool}),private_projection("empty"))
                .await.expect("current privacy applies to retained results");
            assert!(!serde_json::to_string(&protected).expect("encoded protected page").contains("empty"));

            fixture.call(json!({"operation":"pool_finish","poolId":pool})).await;
            fixture.release();
            fixture.call(json!({"operation":"pool_wait","poolId":pool,"timeoutMs":5000})).await;
            let last = fixture.call(json!({"operation":"pool_drain","poolId":pool,"cursor":later["nextCursor"]})).await;
            assert_eq!(last["items"][0]["id"], 1);
            assert_eq!(last["done"], true);
            assert_eq!(last["nextCursor"]["itemIds"], json!([1,2,3]));

            let limited = fixture.call(json!({"operation":"pool_drain","poolId":pool,"maxItems":2})).await;
            assert_eq!(limited["items"].as_array().expect("bounded page").len(), 2);
            assert_eq!(limited["hasMore"], true);
            assert_eq!(limited["done"], false);
            let tail = fixture.call(json!({"operation":"pool_drain","poolId":pool,"cursor":limited["nextCursor"],"maxItems":2})).await;
            assert_eq!(tail["items"][0]["id"], 3);
            assert_eq!(tail["done"], true);
            fixture.assert_reaped();
        });
    }

    #[test]
    fn cancelled_pool_drain_retains_completed_results_and_settles_unfinished_items() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(RPC_CHILD);
        runtime().block_on(async {
            let started = fixture.call(json!({"operation":"pool_start","agent":"worker","concurrency":2,"tasks":["immediate answer","hold"]})).await;
            let pool = field(&started, "poolId");
            fixture.call(json!({"operation":"pool_wait","poolId":pool,"itemId":1,"timeoutMs":5000})).await;
            fixture.call(json!({"operation":"pool_close","poolId":pool})).await;
            let page = fixture.call(json!({"operation":"pool_drain","poolId":pool})).await;
            assert_eq!(page["status"], "cancelled");
            assert_eq!(page["done"], true);
            assert_eq!(page["pendingItems"], 0);
            assert_eq!(page["items"][0]["status"], "completed");
            assert_eq!(page["items"][1]["status"], "cancelled");
            assert_eq!(page["items"][1]["result"]["isError"], true);
            assert_eq!(page["items"][0]["result"]["details"]["results"][0]["output"], "empty");
            fixture.assert_reaped();
        });
    }

    #[test]
    fn drain_cursors_reject_foreign_identity_duplicate_unsorted_and_unbounded_ids() {
        for cursor in [
            Value::Null,
            json!({}),
            json!({"schema":CURSOR_SCHEMA,"poolId":"other","itemIds":[]}),
            json!({"schema":"wrong","poolId":"pool","itemIds":[]}),
            json!({"schema":CURSOR_SCHEMA,"poolId":"pool","itemIds":[1,1]}),
            json!({"schema":CURSOR_SCHEMA,"poolId":"pool","itemIds":[2,1]}),
            json!({"schema":CURSOR_SCHEMA,"poolId":"pool","itemIds":[0]}),
            json!({"schema":CURSOR_SCHEMA,"poolId":"pool","itemIds":[33]}),
            json!({"schema":CURSOR_SCHEMA,"poolId":"pool","itemIds":[1.0]}),
            json!({"schema":CURSOR_SCHEMA,"poolId":"pool","itemIds":[true]}),
            json!({"schema":CURSOR_SCHEMA,"poolId":"pool","itemIds":[],"extra":true}),
        ] {
            assert!(DrainRequest::parse(&json!({"cursor":cursor}), "pool").is_err());
        }
        for max_items in [json!(0), json!(5), json!(1.5), json!("2"), Value::Null] {
            assert!(DrainRequest::parse(&json!({"maxItems":max_items}), "pool").is_err());
        }
        let request = DrainRequest::parse(&json!({}), "pool").expect("empty acknowledgment");
        assert!(request.acknowledged.is_empty());
        assert_eq!(request.max_items, 4);
    }

    #[test]
    fn idle_pool_assignment_uses_current_context_pressure_after_compaction() {
        let _guard = crate::jobs::process_test_guard();
        let fixture = Fixture::new(
            r#"
printf '%s\n' "$$" >> launches
memory=empty
tokens=0
window=100
while IFS= read -r line; do
    id=${line#*\"id\":\"}
    id=${id%%\"*}
    case "$line" in
        *'"type":"get_state"'*)
            printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"isStreaming":false,"isCompacting":false,"contextTokens":%s,"contextWindow":%s}}\n' "$id" "$tokens" "$window"
            ;;
        *'"type":"prompt"'*)
            printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
            printf '%s\n' '{"type":"agent_start"}'
            case "$line" in
                *'Task: wide context'*) memory=wide; tokens=90; window=1000 ;;
                *'Task: narrow context'*) memory=narrow; tokens=20; window=100 ;;
                *'Task: grow context'*) tokens=900 ;;
                *'Task: compact context'*) tokens=1 ;;
            esac
            printf '{"type":"agent_end","messages":[{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"%s"}]}]}\n' "$memory"
            ;;
    esac
done
"#,
        );
        runtime().block_on(async {
            let started = fixture.call(json!({"operation":"pool_start","agent":"worker","concurrency":2,"tasks":["wide context","narrow context"]})).await;
            let pool = field(&started, "poolId");
            let wide = fixture.call(json!({"operation":"pool_wait","poolId":pool,"itemId":1,"timeoutMs":5000})).await;
            let narrow = fixture.call(json!({"operation":"pool_wait","poolId":pool,"itemId":2,"timeoutMs":5000})).await;
            assert_eq!(narrow["workerContexts"][0]["tokens"], 90);
            assert_eq!(narrow["workerContexts"][1]["tokens"], 20);

            fixture.call(json!({"operation":"pool_push","poolId":pool,"tasks":["grow context"]})).await;
            let grown = fixture.call(json!({"operation":"pool_wait","poolId":pool,"itemId":3,"timeoutMs":5000})).await;
            // 90/1000 is less pressure than 20/100 despite having more tokens.
            assert_eq!(native_result(&grown)["pid"], native_result(&wide)["pid"]);
            assert_eq!(grown["workerContexts"][0]["tokens"], 900);

            fixture.call(json!({"operation":"pool_push","poolId":pool,"tasks":["compact context"]})).await;
            let compacted = fixture.call(json!({"operation":"pool_wait","poolId":pool,"itemId":4,"timeoutMs":5000})).await;
            assert_eq!(native_result(&compacted)["pid"], native_result(&narrow)["pid"]);
            assert_eq!(compacted["workerContexts"][1]["tokens"], 1);

            fixture.call(json!({"operation":"pool_push","poolId":pool,"tasks":["recall"]})).await;
            let next = fixture.call(json!({"operation":"pool_wait","poolId":pool,"itemId":5,"timeoutMs":5000})).await;
            assert_eq!(native_result(&next)["output"], "narrow");
            fixture.call(json!({"operation":"pool_finish","poolId":pool})).await;
            fixture.call(json!({"operation":"pool_wait","poolId":pool,"timeoutMs":5000})).await;
            fixture.assert_reaped();
        });
    }

    #[test]
    fn busy_workers_balance_queue_depth_without_context_reassignment() {
        let idle = WorkerLoad {
            index: 0,
            active: 0,
            latest: 20,
            available: true,
            tokens: 99,
            window: 100,
        };
        let busy = WorkerLoad {
            index: 1,
            active: 1,
            latest: 1,
            available: true,
            tokens: 1,
            window: 100,
        };
        assert!(idle.compare(&busy).is_lt());
        let queued = WorkerLoad { active: 2, ..idle };
        assert!(busy.compare(&queued).is_lt());
        let unknown = WorkerLoad {
            index: 0,
            active: 0,
            latest: 1,
            available: true,
            tokens: u64::MAX,
            window: 1,
        };
        let known = WorkerLoad {
            active: 0,
            tokens: u64::MAX,
            window: u64::MAX,
            ..busy
        };
        assert!(known.compare(&unknown).is_lt());
    }
}
