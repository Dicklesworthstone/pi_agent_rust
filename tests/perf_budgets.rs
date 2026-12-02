//! Performance budget definitions and enforcement tests (bd-1fc4).
//!
//! Centralizes all performance budgets for the Pi Agent Rust runtime. Each budget
//! has an explicit threshold, measurement methodology, and CI enforcement path.
//!
//! Budgets are validated against actual benchmark data when available.
//! Run with: `cargo test --test perf_budgets -- --nocapture`

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::unreadable_literal,
    clippy::collapsible_if,
    clippy::redundant_clone,
    clippy::manual_range_contains,
    clippy::cloned_ref_to_slice_refs,
    clippy::too_many_lines,
    clippy::suboptimal_flops
)]

use pi::perf_build::{
    BINARY_SIZE_RELEASE_BUDGET_MB, BUILD_FINGERPRINT_CONTRACT, BenchmarkBuildVerification,
    BenchmarkProvenance, CANONICAL_PIJS_PERF_FEATURES, MeasurementControlError,
    VerifiedBinarySizeMeasurement, VerifiedColdLoadMeasurement, VerifiedIdleRssMeasurement,
    benchmark_provenance_config_hash, matches_canonical_perf_build_fingerprint,
    matches_canonical_pijs_perf_features, profile_from_target_path, sha256_file,
    verify_binary_size_measurement_control_with_relocated_artifact,
    verify_cold_load_measurement_control_with_relocated_artifact,
    verify_idle_rss_measurement_control_with_relocated_artifact,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum BudgetComparison {
    Maximum,
    Minimum,
}

impl BudgetComparison {
    fn passes(self, actual: f64, threshold: f64) -> bool {
        match self {
            Self::Maximum => actual <= threshold,
            Self::Minimum => actual >= threshold,
        }
    }

    const fn symbol(self) -> &'static str {
        match self {
            Self::Maximum => "<=",
            Self::Minimum => ">=",
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Maximum => "maximum",
            Self::Minimum => "minimum",
        }
    }
}

// ─── Budget Definitions ──────────────────────────────────────────────────────

/// A single performance budget with threshold and measurement context.
#[derive(Debug, Clone, Serialize)]
struct Budget {
    /// Human-readable name.
    name: &'static str,
    /// Category (startup, extension, tool, memory, binary).
    category: &'static str,
    /// The metric being measured (e.g., "p95 latency", "RSS").
    metric: &'static str,
    /// Unit of measurement (ms, us, MB, count).
    unit: &'static str,
    /// Comparison boundary interpreted according to `comparison`.
    threshold: f64,
    /// Whether passing requires the measured value to stay at or below the
    /// threshold, or at or above it.
    comparison: BudgetComparison,
    /// Measurement methodology.
    methodology: &'static str,
    /// Whether this budget is enforced in CI.
    ci_enforced: bool,
}

/// All performance budgets for the Pi Agent Rust runtime.
const BUDGETS: &[Budget] = &[
    // ── Startup ──────────────────────────────────────────────────────────
    Budget {
        name: "startup_version_p95",
        category: "startup",
        metric: "p95 latency",
        unit: "ms",
        threshold: 100.0,
        comparison: BudgetComparison::Maximum,
        methodology: "hyperfine: `pi --version` (10 runs, 3 warmup)",
        ci_enforced: true,
    },
    Budget {
        name: "startup_full_agent_p95",
        category: "startup",
        metric: "p95 latency",
        unit: "ms",
        threshold: 200.0,
        comparison: BudgetComparison::Maximum,
        methodology: "hyperfine: `pi --print '.'` with full init (10 runs, 3 warmup)",
        ci_enforced: false, // Requires API key or VCR
    },
    // ── Extension Loading ────────────────────────────────────────────────
    Budget {
        name: "ext_cold_load_simple_p95",
        category: "extension",
        metric: "p95 cold load time",
        unit: "ms",
        threshold: 29.180416,
        comparison: BudgetComparison::Maximum,
        methodology: "criterion: load_init_cold mean point estimate for simple single-file extensions; 20 independent 10-sample processes, conformal amendment bd-sog97.5",
        ci_enforced: true,
    },
    Budget {
        name: "ext_cold_load_complex_p95",
        category: "extension",
        metric: "p95 cold load time",
        unit: "ms",
        threshold: 50.0,
        comparison: BudgetComparison::Maximum,
        methodology: "criterion: load_init_cold for multi-registration extensions (10 samples)",
        ci_enforced: false,
    },
    Budget {
        name: "ext_load_60_total",
        category: "extension",
        metric: "total load time (60 official extensions)",
        unit: "ms",
        threshold: 10000.0, // 10 seconds total for all 60
        comparison: BudgetComparison::Maximum,
        methodology: "conformance runner: sequential load of all 60 official extensions",
        ci_enforced: false,
    },
    // ── Tool Call ─────────────────────────────────────────────────────────
    Budget {
        name: "tool_call_latency_mean",
        category: "tool_call",
        metric: "mean per-call latency",
        unit: "us",
        threshold: 200.0,
        comparison: BudgetComparison::Maximum,
        methodology: "pijs_workload: arithmetic mean across exactly 2000 iterations x 1 tool call, executable-path-verified perf profile",
        ci_enforced: true,
    },
    Budget {
        name: "tool_call_throughput_min",
        category: "tool_call",
        metric: "minimum calls/sec",
        unit: "calls/sec",
        threshold: 5000.0, // Must meet or exceed 5k calls/sec
        comparison: BudgetComparison::Minimum,
        methodology: "pijs_workload: aggregate throughput across exactly 2000 iterations x 10 tool calls, executable-path-verified perf profile",
        ci_enforced: true,
    },
    // ── Event Dispatch ───────────────────────────────────────────────────
    Budget {
        name: "event_dispatch_p99",
        category: "event_dispatch",
        metric: "p99 dispatch latency",
        unit: "us",
        threshold: 5000.0, // 5ms
        comparison: BudgetComparison::Maximum,
        methodology: "criterion: event_hook dispatch for before_agent_start (100 samples)",
        ci_enforced: false,
    },
    // ── Context Intelligence ─────────────────────────────────────────────
    Budget {
        name: "context_graph_build_cold_p95",
        category: "context_intelligence",
        metric: "p95 cold graph build latency",
        unit: "ms",
        threshold: 500.0,
        comparison: BudgetComparison::Maximum,
        methodology: "criterion: semantic_context/graph_build_cold on large filesystem fixture",
        ci_enforced: true,
    },
    Budget {
        name: "context_graph_build_warm_p95",
        category: "context_intelligence",
        metric: "p95 warm graph build latency",
        unit: "ms",
        threshold: 250.0,
        comparison: BudgetComparison::Maximum,
        methodology: "criterion: semantic_context/graph_build_warm on large filesystem fixture",
        ci_enforced: true,
    },
    Budget {
        name: "context_incremental_update_p95",
        category: "context_intelligence",
        metric: "p95 single-change rebuild latency",
        unit: "ms",
        threshold: 250.0,
        comparison: BudgetComparison::Maximum,
        methodology: "criterion: semantic_context/incremental_update rebuild after one changed file",
        ci_enforced: true,
    },
    Budget {
        name: "context_planning_p95",
        category: "context_intelligence",
        metric: "p95 planner latency",
        unit: "ms",
        threshold: 50.0,
        comparison: BudgetComparison::Maximum,
        methodology: "criterion: semantic_context/planning on large graph fixture",
        ci_enforced: true,
    },
    Budget {
        name: "context_bundle_serialization_p95",
        category: "context_intelligence",
        metric: "p95 bundle serialization latency",
        unit: "ms",
        threshold: 25.0,
        comparison: BudgetComparison::Maximum,
        methodology: "criterion: semantic_context/bundle_serialization on large bundle fixture",
        ci_enforced: true,
    },
    Budget {
        name: "context_bundle_estimated_bytes_max",
        category: "context_intelligence",
        metric: "bundle estimated size",
        unit: "bytes",
        threshold: 262_144.0,
        comparison: BudgetComparison::Maximum,
        methodology: "semantic_context budget artifact: estimated selected bundle bytes",
        ci_enforced: true,
    },
    // ── Policy Evaluation ────────────────────────────────────────────────
    Budget {
        name: "policy_eval_p99",
        category: "policy",
        metric: "p99 evaluation time",
        unit: "ns",
        threshold: 500.0,
        comparison: BudgetComparison::Maximum,
        methodology: "criterion: ext_policy/evaluate with various modes and capabilities",
        ci_enforced: true,
    },
    // ── Memory ───────────────────────────────────────────────────────────
    Budget {
        name: "idle_memory_rss",
        category: "memory",
        metric: "RSS at idle",
        unit: "MB",
        threshold: 50.0,
        comparison: BudgetComparison::Maximum,
        methodology: "sysinfo: measure RSS after startup, before any user input",
        ci_enforced: true,
    },
    Budget {
        name: "sustained_load_rss_growth",
        category: "memory",
        metric: "RSS growth under 30s sustained load",
        unit: "percent",
        threshold: 5.0,
        comparison: BudgetComparison::Maximum,
        methodology: "stress test: 15 extensions, 50 events/sec for 30 seconds",
        ci_enforced: false,
    },
    // ── Binary Size ──────────────────────────────────────────────────────
    Budget {
        name: "binary_size_release",
        category: "binary",
        metric: "release binary size",
        unit: "MB",
        threshold: BINARY_SIZE_RELEASE_BUDGET_MB,
        comparison: BudgetComparison::Maximum,
        methodology: "ls -la target/release/pi (stripped)",
        ci_enforced: true,
    },
    // ── Protocol Parsing ─────────────────────────────────────────────────
    Budget {
        name: "protocol_parse_p99",
        category: "protocol",
        metric: "p99 parse+validate time",
        unit: "us",
        threshold: 50.0,
        comparison: BudgetComparison::Maximum,
        methodology: "criterion: ext_protocol/parse_and_validate for host_call and log messages",
        ci_enforced: true,
    },
];

/// Canonical cross-language inventory serialization used by release consumers.
///
/// Array and field order are fixed. Thresholds use exactly six decimal places,
/// avoiding parser-dependent `100` versus `100.0` spellings while retaining all
/// precision used by the v0.2.0 budget inventory.
fn budget_inventory_canonical_json() -> String {
    let mut canonical = String::from("[");
    for (index, budget) in BUDGETS.iter().enumerate() {
        if index != 0 {
            canonical.push(',');
        }
        let name = serde_json::to_string(budget.name).expect("serialize budget name");
        let category = serde_json::to_string(budget.category).expect("serialize budget category");
        let metric = serde_json::to_string(budget.metric).expect("serialize budget metric");
        let unit = serde_json::to_string(budget.unit).expect("serialize budget unit");
        let comparison =
            serde_json::to_string(budget.comparison.as_str()).expect("serialize comparison");
        let methodology = serde_json::to_string(budget.methodology).expect("serialize methodology");
        let _ = write!(
            canonical,
            "{{\"name\":{name},\"category\":{category},\"metric\":{metric},\"unit\":{unit},\"threshold\":{:.6},\"comparison\":{comparison},\"ci_enforced\":{},\"methodology\":{methodology}}}",
            budget.threshold, budget.ci_enforced
        );
    }
    canonical.push(']');
    canonical
}

fn budget_inventory_sha256() -> String {
    let digest = Sha256::digest(budget_inventory_canonical_json().as_bytes());
    pi::package_manager::hex_encode(&digest)
}

const DEFAULT_MAX_ARTIFACT_AGE_HOURS: f64 = 24.0;
const BUN_KILLER_MAX_RUST_VS_BUN_RATIO: f64 = 0.33;
const CONTEXT_BENCH_CASE: &str = "large_workspace";
const CONTEXT_INTELLIGENCE_PERF_SCHEMA: &str = "pi.semantic_context.performance_budget.v1";
const CONTEXT_INTELLIGENCE_BUDGET_METRICS: &[(&str, &str)] = &[
    (
        "context_graph_build_cold_p95",
        "context_graph_build_cold_ms",
    ),
    (
        "context_graph_build_warm_p95",
        "context_graph_build_warm_ms",
    ),
    (
        "context_incremental_update_p95",
        "context_incremental_update_ms",
    ),
    ("context_planning_p95", "context_planning_ms"),
    (
        "context_bundle_serialization_p95",
        "context_bundle_serialization_ms",
    ),
    (
        "context_bundle_estimated_bytes_max",
        "context_bundle_estimated_bytes",
    ),
];
const CONTEXT_INTELLIGENCE_CACHE_FIELDS: &[&str] =
    &["cold_graph_build", "warm_graph_build", "incremental_update"];
const PIJS_REGRESSION_GATE_ITERATIONS: u64 = 2_000;
const BINARY_SIZE_CONTROL_FILE: &str = "binary_size_measurement.json";
const COLD_LOAD_CONTROL_FILE: &str = "cold_load_measurement.json";
const IDLE_RSS_CONTROL_FILE: &str = "idle_memory_rss.json";
const POST_GENERATION_MODE_ENV: &str = "PI_PERF_POST_GENERATION";
const POST_GENERATION_EXPECTED_COMMIT_ENV: &str = "PI_PERF_EXPECTED_SOURCE_COMMIT";
const POST_GENERATION_INVENTORY_FILE: &str = "post_generation_evidence_inventory.json";
const POST_GENERATION_REQUIRED_INPUT_PATHS: &[&str] = &[
    "context_intelligence/perf_budget.json",
    "criterion/ext_load_init/load_init_cold/hello/new/estimates.json",
    "criterion/ext_load_init/load_init_cold/pirate/new/estimates.json",
    "criterion/ext_policy/evaluate/permissive_allow/new/estimates.json",
    "criterion/ext_policy/evaluate/prompt_allow/new/estimates.json",
    "criterion/ext_policy/evaluate/prompt_deny/new/estimates.json",
    "criterion/ext_policy/evaluate/prompt_prompt/new/estimates.json",
    "criterion/ext_policy/evaluate/strict_allow/new/estimates.json",
    "criterion/ext_policy/evaluate/strict_deny/new/estimates.json",
    "criterion/ext_protocol/parse_and_validate/host_call_small/new/estimates.json",
    "criterion/ext_protocol/parse_and_validate/log_big/new/estimates.json",
    "criterion/semantic_context/bundle_serialization/large_workspace/new/sample.json",
    "criterion/semantic_context/graph_build_cold/large_workspace/new/sample.json",
    "criterion/semantic_context/graph_build_warm/large_workspace/new/sample.json",
    "criterion/semantic_context/incremental_update/large_workspace/new/sample.json",
    "criterion/semantic_context/planning/large_workspace/new/sample.json",
    "criterion/startup/help/warm/new/estimates.json",
    "criterion/startup/list_models/warm/new/estimates.json",
    "criterion/startup/version/warm/new/estimates.json",
    "extension_benchmark_stratification.json",
    "perf/examples/pijs_workload",
    "phase1_matrix_validation.json",
    "pijs_workload.jsonl",
    "post_generation_producer_admission.json",
    "release/pi",
    "release_evidence/binary_size_measurement.json",
    "release_evidence/cold_load_measurement.json",
    "release_evidence/idle_memory_rss.json",
];
const POST_GENERATION_ARTIFACT_OVERRIDE_ENVS: &[&str] = &[
    "PERF_RELEASE_BINARY_PATH",
    "PERF_BINARY_SIZE_CONTROL_PATH",
    "PERF_COLD_LOAD_CONTROL_PATH",
    "PERF_IDLE_RSS_CONTROL_PATH",
    "PERF_CONTEXT_INTELLIGENCE_BUDGET_JSON",
    "PERF_EXTENSION_STRATIFICATION_JSON",
    "PERF_PHASE1_MATRIX_VALIDATION_JSON",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct PostGenerationEvidencePolicy {
    root: PathBuf,
    expected_source_commit: String,
    correlation_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PostGenerationEvidenceInventory {
    schema: String,
    source_commit: String,
    source_dirty: bool,
    correlation_id: String,
    run_instance_id: String,
    entries: Vec<PostGenerationEvidenceInventoryEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PostGenerationEvidenceInventoryEntry {
    logical_input_id: String,
    path: String,
    sha256: String,
    size_bytes: u64,
}

// ─── Data Readers ────────────────────────────────────────────────────────────

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn post_generation_mode_is_active_from(raw: Option<&OsStr>) -> bool {
    raw.is_some_and(|value| !value.is_empty() && value != OsStr::new("0"))
}

fn post_generation_mode_is_active() -> bool {
    post_generation_mode_is_active_from(std::env::var_os(POST_GENERATION_MODE_ENV).as_deref())
}

fn validate_post_generation_source_commit(raw: Option<&OsStr>) -> Result<String, String> {
    let source_commit = raw
        .and_then(OsStr::to_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{POST_GENERATION_EXPECTED_COMMIT_ENV} must be set"))?;
    if source_commit.len() != 40
        || !source_commit
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        || source_commit.bytes().all(|byte| byte == b'0')
    {
        return Err(format!(
            "{POST_GENERATION_EXPECTED_COMMIT_ENV} must be a full lowercase nonzero Git SHA-1"
        ));
    }
    Ok(source_commit.to_string())
}

fn validate_post_generation_correlation_id(raw: Option<&OsStr>) -> Result<String, String> {
    raw.and_then(OsStr::to_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "CI_CORRELATION_ID must be a non-empty UTF-8 value".to_string())
}

fn resolve_post_generation_evidence_root(
    project_root: &Path,
    raw_evidence_root: Option<&OsStr>,
) -> Result<PathBuf, String> {
    let canonical_project_root = std::fs::canonicalize(project_root).map_err(|error| {
        format!(
            "cannot canonicalize project root {}: {error}",
            project_root.display()
        )
    })?;
    let raw_evidence_root = raw_evidence_root
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "PERF_EVIDENCE_DIR must name exactly one evidence root".to_string())?;
    let raw_path = PathBuf::from(raw_evidence_root);
    if raw_path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err("PERF_EVIDENCE_DIR must not contain '.' or '..' components".to_string());
    }
    let candidate = if raw_path.is_absolute() {
        raw_path
    } else {
        canonical_project_root.join(raw_path)
    };
    let relative = candidate
        .strip_prefix(&canonical_project_root)
        .map_err(|_| "PERF_EVIDENCE_DIR must be confined beneath the project root".to_string())?;
    if relative.as_os_str().is_empty() {
        return Err("PERF_EVIDENCE_DIR must not equal the project root".to_string());
    }

    let mut cursor = canonical_project_root.clone();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err("PERF_EVIDENCE_DIR has an unsupported path component".to_string());
        };
        cursor.push(component);
        let metadata = std::fs::symlink_metadata(&cursor)
            .map_err(|error| format!("cannot inspect evidence-root component: {error}"))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "PERF_EVIDENCE_DIR contains a symlink component: {}",
                cursor.display()
            ));
        }
    }
    if !cursor.is_dir() {
        return Err("PERF_EVIDENCE_DIR must identify an existing directory".to_string());
    }
    let canonical_evidence_root = std::fs::canonicalize(&cursor).map_err(|error| {
        format!(
            "cannot canonicalize evidence root {}: {error}",
            cursor.display()
        )
    })?;
    if canonical_evidence_root != cursor {
        return Err("PERF_EVIDENCE_DIR must not resolve through a symlink".to_string());
    }
    Ok(canonical_evidence_root)
}

#[allow(clippy::too_many_arguments)]
fn post_generation_evidence_policy_from_inputs(
    project_root: &Path,
    raw_mode: Option<&OsStr>,
    raw_evidence_root: Option<&OsStr>,
    raw_alternate_roots: Option<&OsStr>,
    raw_expected_source_commit: Option<&OsStr>,
    raw_correlation_id: Option<&OsStr>,
    present_artifact_overrides: &[&str],
) -> Result<Option<PostGenerationEvidencePolicy>, String> {
    match raw_mode {
        None => return Ok(None),
        Some(value) if value.is_empty() || value == OsStr::new("0") => return Ok(None),
        Some(value) if value == OsStr::new("1") => {}
        Some(value) => {
            return Err(format!(
                "{POST_GENERATION_MODE_ENV} must be exactly 0 or 1, got {:?}",
                value.to_string_lossy()
            ));
        }
    }
    if raw_alternate_roots.is_some() {
        return Err("PERF_EVIDENCE_DIRS is forbidden in post-generation mode".to_string());
    }
    if !present_artifact_overrides.is_empty() {
        return Err(format!(
            "per-artifact evidence overrides are forbidden in post-generation mode: {}",
            present_artifact_overrides.join(", ")
        ));
    }
    Ok(Some(PostGenerationEvidencePolicy {
        root: resolve_post_generation_evidence_root(project_root, raw_evidence_root)?,
        expected_source_commit: validate_post_generation_source_commit(raw_expected_source_commit)?,
        correlation_id: validate_post_generation_correlation_id(raw_correlation_id)?,
    }))
}

fn post_generation_evidence_policy(
    project_root: &Path,
) -> Result<Option<PostGenerationEvidencePolicy>, String> {
    let present_artifact_overrides = POST_GENERATION_ARTIFACT_OVERRIDE_ENVS
        .iter()
        .copied()
        .filter(|name| std::env::var_os(name).is_some())
        .collect::<Vec<_>>();
    post_generation_evidence_policy_from_inputs(
        project_root,
        std::env::var_os(POST_GENERATION_MODE_ENV).as_deref(),
        std::env::var_os("PERF_EVIDENCE_DIR").as_deref(),
        std::env::var_os("PERF_EVIDENCE_DIRS").as_deref(),
        std::env::var_os(POST_GENERATION_EXPECTED_COMMIT_ENV).as_deref(),
        std::env::var_os("CI_CORRELATION_ID").as_deref(),
        &present_artifact_overrides,
    )
}

fn validate_inventory_relative_path(raw: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw);
    if raw.is_empty()
        || raw.contains('\\')
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        || portable_relative_path(&path) != raw
    {
        return Err(format!("invalid inventory-relative path {raw:?}"));
    }
    Ok(path)
}

fn collect_post_generation_evidence_files(
    root: &Path,
    directory: &Path,
    files: &mut BTreeMap<String, (u64, String)>,
) -> Result<(), String> {
    let entries = std::fs::read_dir(directory).map_err(|error| {
        format!(
            "cannot read evidence directory {}: {error}",
            directory.display()
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read evidence entry: {error}"))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| {
            format!("cannot inspect evidence entry {}: {error}", path.display())
        })?;
        if file_type.is_symlink() {
            return Err(format!(
                "evidence package contains symlink: {}",
                path.display()
            ));
        }
        if file_type.is_dir() {
            collect_post_generation_evidence_files(root, &path, files)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(format!(
                "evidence package contains non-regular entry: {}",
                path.display()
            ));
        }
        let relative = path
            .strip_prefix(root)
            .map(portable_relative_path)
            .map_err(|_| format!("evidence entry escaped root: {}", path.display()))?;
        if relative == POST_GENERATION_INVENTORY_FILE {
            continue;
        }
        let metadata = std::fs::metadata(&path)
            .map_err(|error| format!("cannot inspect evidence file {}: {error}", path.display()))?;
        let digest = sha256_file(&path)
            .map_err(|error| format!("cannot hash evidence file {}: {error}", path.display()))?;
        if files
            .insert(relative.clone(), (metadata.len(), digest))
            .is_some()
        {
            return Err(format!("duplicate evidence path {relative:?}"));
        }
    }
    Ok(())
}

fn is_valid_clean_overlay_receipt(
    receipt: &str,
    expected_source_commit: &str,
    overlay_fingerprint: &str,
) -> bool {
    let prefix = format!(
        "[RCH] clean-overlay receipt: base={expected_source_commit} overlay-fingerprint={overlay_fingerprint}"
    );
    let Some(suffix) = receipt.strip_prefix(&prefix) else {
        return false;
    };
    if suffix.is_empty() {
        return true;
    }
    suffix.strip_prefix(" tree=").is_some_and(|tree| {
        tree.len() == 40
            && tree
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    })
}

fn validate_admission_receipts(
    payload: &Value,
    field: &str,
    label: &str,
    required: &BTreeMap<&str, (&str, &str)>,
    expected_source_commit: &str,
) -> Result<(), String> {
    let entries = payload
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("post-generation producer admission has no {label} list"))?;
    let is_lowercase_sha256 = |value: &str| {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    };
    let mut observed = BTreeMap::new();
    for entry in entries {
        let suite = entry
            .get("suite")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{label} admission entry has no suite"))?;
        let target = entry
            .get("target")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{label} admission {suite} has no target"))?;
        let kind = entry
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{label} admission {suite} has no kind"))?;
        let remote_marker = entry
            .get("remote_marker")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{label} admission {suite} has no remote marker"))?;
        let remote_worker = entry
            .get("remote_worker")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{label} admission {suite} has no remote worker"))?;
        let clean_overlay_receipt = entry
            .get("clean_overlay_receipt")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{label} admission {suite} has no clean-overlay receipt"))?;
        let overlay_fingerprint = entry
            .get("overlay_fingerprint")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{label} admission {suite} has no overlay fingerprint"))?;
        let marker_tail = remote_marker
            .strip_prefix("[RCH] remote ")
            .and_then(|tail| tail.strip_suffix(')'))
            .and_then(|tail| tail.split_once(" ("));
        if !is_lowercase_sha256(overlay_fingerprint)
            || marker_tail.is_none_or(|(worker, timing)| {
                worker != remote_worker
                    || worker.is_empty()
                    || worker.chars().any(char::is_whitespace)
                    || timing.is_empty()
                    || timing.contains(')')
            })
            || !is_valid_clean_overlay_receipt(
                clean_overlay_receipt,
                expected_source_commit,
                overlay_fingerprint,
            )
            || entry
                .get("remote_execution_verified")
                .and_then(Value::as_bool)
                != Some(true)
        {
            return Err(format!(
                "{label} admission {suite} has invalid remote proof metadata"
            ));
        }
        if observed.insert(suite, (target, kind)).is_some() {
            return Err(format!("duplicate {label} admission suite {suite}"));
        }
    }
    if &observed != required {
        return Err(format!(
            "post-generation producer admission {label} suite contract mismatch"
        ));
    }
    Ok(())
}

fn validate_post_generation_producer_admission(
    policy: &PostGenerationEvidencePolicy,
) -> Result<(), String> {
    let path = policy.root.join("post_generation_producer_admission.json");
    let metadata = std::fs::symlink_metadata(&path)
        .map_err(|error| format!("post-generation producer admission is missing: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("post-generation producer admission must be a regular file".to_string());
    }
    let payload: Value = serde_json::from_slice(
        &std::fs::read(&path)
            .map_err(|error| format!("cannot read producer admission: {error}"))?,
    )
    .map_err(|error| format!("invalid producer admission JSON: {error}"))?;
    let staged_run_instance_id = policy
        .root
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| "post-generation evidence root has no run-instance component".to_string())?;
    for (field, expected) in [
        ("schema", "pi.perf.post_generation_producer_admission.v1"),
        ("source_commit", policy.expected_source_commit.as_str()),
        ("correlation_id", policy.correlation_id.as_str()),
        ("run_instance_id", staged_run_instance_id),
        ("cargo_profile", "perf"),
        ("status", "ready"),
        ("proof_scope", "producer_execution_receipts"),
        ("artifact_binding", "post_generation_evidence_inventory"),
    ] {
        if payload.get(field).and_then(Value::as_str) != Some(expected) {
            return Err(format!(
                "post-generation producer admission {field} mismatch"
            ));
        }
    }
    if payload.get("source_dirty").and_then(Value::as_bool) != Some(false)
        || payload.get("failure_count").and_then(Value::as_u64) != Some(0)
        || payload
            .get("failures")
            .and_then(Value::as_array)
            .is_none_or(|failures| !failures.is_empty())
    {
        return Err("post-generation producer admission is not failure-free".to_string());
    }

    let required_producers = BTreeMap::from([
        ("bench_scenario", ("bench_scenario_runner", "cargo_test")),
        ("ext_bench_harness", ("ext_bench_harness", "cargo_test")),
        ("perf_bench_harness", ("perf_bench_harness", "cargo_test")),
        ("criterion_extensions", ("extensions", "criterion")),
        ("criterion_pijs", ("pijs_workload", "criterion")),
        ("criterion_system", ("system", "criterion")),
        (
            "criterion_semantic_context",
            ("semantic_context", "criterion"),
        ),
    ]);
    let required_support_checks = BTreeMap::from([
        ("bench_schema", ("bench_schema", "cargo_test")),
        ("perf_regression", ("perf_regression", "cargo_test")),
        ("perf_comparison", ("perf_comparison", "cargo_test")),
        (
            "perf_baseline_variance",
            ("perf_baseline_variance", "cargo_test"),
        ),
    ]);
    validate_admission_receipts(
        &payload,
        "producers",
        "producer",
        &required_producers,
        &policy.expected_source_commit,
    )?;
    validate_admission_receipts(
        &payload,
        "support_checks",
        "support check",
        &required_support_checks,
        &policy.expected_source_commit,
    )?;
    Ok(())
}

fn validate_post_generation_evidence_inventory(
    policy: &PostGenerationEvidencePolicy,
) -> Result<(), String> {
    let inventory_path = policy.root.join(POST_GENERATION_INVENTORY_FILE);
    let metadata = std::fs::symlink_metadata(&inventory_path).map_err(|error| {
        format!("post-generation evidence inventory is missing or unreadable: {error}")
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("post-generation evidence inventory must be a regular file".to_string());
    }
    let bytes = std::fs::read(&inventory_path)
        .map_err(|error| format!("cannot read post-generation evidence inventory: {error}"))?;
    let inventory: PostGenerationEvidenceInventory = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid post-generation evidence inventory: {error}"))?;
    if inventory.schema != "pi.perf.post_generation_evidence_inventory.v1" {
        return Err("post-generation evidence inventory has the wrong schema".to_string());
    }
    if inventory.source_commit != policy.expected_source_commit {
        return Err("post-generation evidence inventory source_commit mismatch".to_string());
    }
    if inventory.source_dirty {
        return Err("post-generation evidence inventory source_dirty must equal false".to_string());
    }
    if inventory.correlation_id != policy.correlation_id {
        return Err("post-generation evidence inventory correlation_id mismatch".to_string());
    }
    if inventory.run_instance_id.len() != 64
        || !inventory
            .run_instance_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(
            "post-generation evidence inventory run_instance_id must be 64 lowercase hex characters"
                .to_string(),
        );
    }
    let staged_run_instance_id =
        policy
            .root
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| {
                "post-generation evidence root has no UTF-8 run-instance component".to_string()
            })?;
    if inventory.run_instance_id != staged_run_instance_id {
        return Err(format!(
            "post-generation evidence inventory run_instance_id does not match its staged root (inventory={}, root={staged_run_instance_id})",
            inventory.run_instance_id
        ));
    }
    if inventory.entries.is_empty() {
        return Err("post-generation evidence inventory contains no inputs".to_string());
    }

    let mut expected_files = BTreeMap::new();
    let mut logical_input_ids = BTreeSet::new();
    for entry in inventory.entries {
        let relative_path = validate_inventory_relative_path(&entry.path)?;
        if relative_path == Path::new(POST_GENERATION_INVENTORY_FILE) {
            return Err("the evidence inventory must not list itself".to_string());
        }
        if entry.logical_input_id.trim().is_empty()
            || !logical_input_ids.insert(entry.logical_input_id.clone())
        {
            return Err(format!(
                "duplicate or empty logical_input_id {:?}",
                entry.logical_input_id
            ));
        }
        if entry.logical_input_id != format!("file:{}", entry.path) {
            return Err(format!(
                "logical_input_id {:?} does not match inventory path {:?}",
                entry.logical_input_id, entry.path
            ));
        }
        if entry.sha256.len() != 64
            || !entry
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(format!("invalid inventory metadata for {:?}", entry.path));
        }
        if expected_files
            .insert(entry.path.clone(), (entry.size_bytes, entry.sha256))
            .is_some()
        {
            return Err(format!("duplicate inventory path {:?}", entry.path));
        }
    }

    let mut observed_files = BTreeMap::new();
    collect_post_generation_evidence_files(&policy.root, &policy.root, &mut observed_files)?;
    let required_files = POST_GENERATION_REQUIRED_INPUT_PATHS
        .iter()
        .map(|path| (*path).to_string())
        .collect::<BTreeSet<_>>();
    let inventoried_files = expected_files.keys().cloned().collect::<BTreeSet<_>>();
    if inventoried_files != required_files {
        return Err(format!(
            "post-generation evidence input contract mismatch: missing={:?}, unexpected={:?}",
            required_files
                .difference(&inventoried_files)
                .collect::<Vec<_>>(),
            inventoried_files
                .difference(&required_files)
                .collect::<Vec<_>>()
        ));
    }
    if observed_files != expected_files {
        let expected = expected_files.keys().cloned().collect::<BTreeSet<_>>();
        let observed = observed_files.keys().cloned().collect::<BTreeSet<_>>();
        return Err(format!(
            "post-generation evidence inventory mismatch: missing={:?}, unlisted={:?}, metadata_mismatch={:?}",
            expected.difference(&observed).collect::<Vec<_>>(),
            observed.difference(&expected).collect::<Vec<_>>(),
            expected
                .intersection(&observed)
                .filter(|path| expected_files.get(*path) != observed_files.get(*path))
                .collect::<Vec<_>>()
        ));
    }
    validate_post_generation_producer_admission(policy)?;
    Ok(())
}

fn validate_post_generation_record_lineage(
    root: &Path,
    record: &Value,
    require_source_commit: bool,
) -> Result<(), String> {
    let Some(policy) = post_generation_evidence_policy(root)? else {
        return Ok(());
    };
    let observed_correlation_id = record
        .get("correlation_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "post-generation evidence is missing correlation_id".to_string())?;
    if observed_correlation_id != policy.correlation_id {
        return Err(format!(
            "post-generation correlation_id mismatch (expected={}, observed={observed_correlation_id})",
            policy.correlation_id
        ));
    }
    match record.get("source_commit").and_then(Value::as_str) {
        Some(observed_source_commit) if observed_source_commit != policy.expected_source_commit => {
            return Err(format!(
                "post-generation source_commit mismatch (expected={}, observed={observed_source_commit})",
                policy.expected_source_commit
            ));
        }
        None if require_source_commit => {
            return Err("post-generation evidence is missing source_commit".to_string());
        }
        Some(_) | None => {}
    }
    if record.get("source_dirty").and_then(Value::as_bool) != Some(false) {
        return Err(
            "post-generation evidence must declare source_dirty as boolean false".to_string(),
        );
    }
    Ok(())
}

fn resolve_target_dir(root: &Path, raw_target_dir: Option<&std::ffi::OsStr>) -> PathBuf {
    raw_target_dir.map_or_else(
        || root.join("target"),
        |raw| {
            let target_dir = PathBuf::from(raw);
            if target_dir.is_absolute() {
                target_dir
            } else {
                root.join(target_dir)
            }
        },
    )
}

fn target_dir_candidates_for(
    root: &Path,
    canonical_project_root: &Path,
    raw_target_dir: Option<&std::ffi::OsStr>,
) -> Vec<PathBuf> {
    if root == canonical_project_root {
        vec![resolve_target_dir(root, raw_target_dir)]
    } else {
        // Callers evaluating a fixture root must remain hermetic and must not
        // inherit artifacts from the real project's Cargo target directory.
        vec![root.join("target")]
    }
}

fn target_dir_candidates(root: &Path) -> Vec<PathBuf> {
    if post_generation_mode_is_active() && root == project_root().as_path() {
        return Vec::new();
    }
    target_dir_candidates_for(
        root,
        &project_root(),
        std::env::var_os("CARGO_TARGET_DIR").as_deref(),
    )
}

fn resolve_env_path(root: &Path, path: PathBuf) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }
    Some(if path.is_absolute() {
        path
    } else {
        root.join(path)
    })
}

fn dedup_paths(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
    paths
}

fn perf_evidence_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(raw) = std::env::var_os("PERF_EVIDENCE_DIR")
        && let Some(path) = resolve_env_path(root, PathBuf::from(raw))
    {
        dirs.push(path);
    }
    if post_generation_mode_is_active() {
        return dedup_paths(dirs);
    }
    if let Some(raw) = std::env::var_os("PERF_EVIDENCE_DIRS") {
        for path in std::env::split_paths(&raw) {
            if let Some(path) = resolve_env_path(root, path) {
                dirs.push(path);
            }
        }
    }
    dedup_paths(dirs)
}

fn evidence_dir_paths(root: &Path, relative_paths: &[&str]) -> Vec<PathBuf> {
    perf_evidence_dirs(root)
        .into_iter()
        .flat_map(|dir| {
            relative_paths
                .iter()
                .map(move |relative| dir.join(relative))
        })
        .collect()
}

fn evidence_then_target_paths(
    root: &Path,
    evidence_relative_paths: &[&str],
    target_relative_paths: &[&str],
) -> Vec<PathBuf> {
    let mut paths = evidence_dir_paths(root, evidence_relative_paths);
    for cargo_target_dir in target_dir_candidates(root) {
        paths.extend(
            target_relative_paths
                .iter()
                .map(|relative| cargo_target_dir.join(relative)),
        );
    }
    dedup_paths(paths)
}

fn portable_relative_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn display_source_path(root: &Path, path: &Path) -> String {
    for (index, evidence_dir) in perf_evidence_dirs(root).iter().enumerate() {
        if let Ok(relative) = path.strip_prefix(evidence_dir) {
            return format!("evidence[{index}]://{}", portable_relative_path(relative));
        }
    }
    for (index, target_dir) in target_dir_candidates(root).iter().enumerate() {
        if let Ok(relative) = path.strip_prefix(target_dir) {
            return format!(
                "cargo-target[{index}]://{}",
                portable_relative_path(relative)
            );
        }
    }
    if let Ok(relative) = path.strip_prefix(root) {
        return format!("repo://{}", portable_relative_path(relative));
    }
    format!(
        "external://{}",
        path.file_name()
            .map_or_else(|| "artifact".into(), |name| name.to_string_lossy())
    )
}

fn canonicalize_diagnostic_text(root: &Path, text: &str) -> String {
    let mut replacements = Vec::new();
    for (index, evidence_dir) in perf_evidence_dirs(root).iter().enumerate() {
        replacements.push((
            format!("{}/", evidence_dir.to_string_lossy().trim_end_matches('/')),
            format!("evidence[{index}]://"),
        ));
    }
    for (index, target_dir) in target_dir_candidates(root).iter().enumerate() {
        replacements.push((
            format!("{}/", target_dir.to_string_lossy().trim_end_matches('/')),
            format!("cargo-target[{index}]://"),
        ));
    }
    replacements.push((
        format!("{}/", root.to_string_lossy().trim_end_matches('/')),
        "repo://".to_string(),
    ));
    replacements.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));

    replacements
        .into_iter()
        .fold(text.to_string(), |canonical, (prefix, replacement)| {
            canonical.replace(&prefix, &replacement)
        })
}

fn read_json_file(path: &Path) -> Option<Value> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

fn read_jsonl_file(path: &Path) -> Vec<Value> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn load_perf_sli_matrix() -> Value {
    let path = project_root().join("docs/perf_sli_matrix.json");
    read_json_file(&path).unwrap_or_else(|| {
        eprintln!("failed to parse {}", path.display());
        Value::Null
    })
}

/// Measurement result for a budget check.
#[derive(Debug, Clone, Serialize)]
struct BudgetResult {
    budget_name: String,
    category: String,
    threshold: f64,
    comparison: BudgetComparison,
    unit: String,
    actual: Option<f64>,
    status: String, // "PASS", "FAIL", "NO_DATA"
    source: String,
    ci_enforced: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct DataContractFailure {
    contract_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_name: Option<String>,
    detail: String,
    remediation: String,
}

fn perf_strict_mode() -> bool {
    std::env::var("PI_PERF_STRICT").is_ok_and(|v| v == "1")
}

fn budget_report_generation_enabled(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| value.trim() == "1")
}

fn budget_report_generation_requested() -> bool {
    budget_report_generation_enabled(
        std::env::var("PI_GENERATE_PERF_BUDGET_REPORT")
            .ok()
            .as_deref(),
    )
}

fn max_artifact_age_hours() -> f64 {
    std::env::var("PI_PERF_MAX_ARTIFACT_AGE_HOURS")
        .ok()
        .and_then(|raw| raw.parse::<f64>().ok())
        .filter(|hours| *hours > 0.0)
        .unwrap_or(DEFAULT_MAX_ARTIFACT_AGE_HOURS)
}

fn perf_run_id() -> Option<String> {
    [
        "PERF_CLAIM_CORRELATION_ID",
        "CI_CORRELATION_ID",
        "PI_PERF_CORRELATION_ID",
    ]
    .into_iter()
    .find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

fn tracked_index_flags_are_default(output: &[u8]) -> bool {
    output
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .all(|record| record.starts_with(b"H "))
}

fn git_command_succeeds(root: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Issue-tracker database state is never product source, never packaged, and
/// cannot affect a measurement — but the beads daemon exports `.beads/*` on
/// every issue write and the auto-commit sweeper commits the result, so a
/// whole-worktree cleanliness proxy reports the repository dirty essentially
/// all the time. That silently cost this project its ability to produce
/// claimable performance evidence: `generate_budget_report` binds
/// `source_commit` to whatever `clean_source_commit` returns, so one bead
/// comment landing mid-generation yields `source_commit: null`, a
/// non-authoritative lineage, and an artifact that is blocked no matter how
/// good the numbers are. Excluding the tracker paths is what makes an honest
/// benchmark run bindable. Matched against Git rather than by string prefix so
/// path quoting cannot defeat it.
const TRACKER_STATE_EXCLUDE_PATHSPEC: &str = ":(exclude,top).beads/";

fn clean_source_commit(root: &Path) -> Option<String> {
    let index_flags = Command::new("git")
        .args(["ls-files", "-v", "-z", "--"])
        .current_dir(root)
        .output()
        .ok()?;
    if !index_flags.status.success() || !tracked_index_flags_are_default(&index_flags.stdout) {
        return None;
    }

    let status = Command::new("git")
        .args([
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--",
            TRACKER_STATE_EXCLUDE_PATHSPEC,
        ])
        .current_dir(root)
        .output()
        .ok()?;
    if !status.status.success() || !status.stdout.is_empty() {
        return None;
    }
    if !git_command_succeeds(
        root,
        &[
            "diff",
            "--quiet",
            "--no-ext-diff",
            "HEAD",
            "--",
            TRACKER_STATE_EXCLUDE_PATHSPEC,
        ],
    ) || !git_command_succeeds(
        root,
        &[
            "diff",
            "--cached",
            "--quiet",
            "--no-ext-diff",
            "HEAD",
            "--",
            TRACKER_STATE_EXCLUDE_PATHSPEC,
        ],
    ) {
        return None;
    }
    let mut head_commit = String::from("HEAD^");
    head_commit.push('{');
    head_commit.push_str("commit");
    head_commit.push('}');
    let revision = Command::new("git")
        .args(["rev-parse", "--verify"])
        .arg(head_commit)
        .current_dir(root)
        .output()
        .ok()?;
    if !revision.status.success() {
        return None;
    }
    let commit = String::from_utf8(revision.stdout).ok()?;
    let commit = commit.trim();
    (commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| commit.to_ascii_lowercase())
}

#[allow(clippy::too_many_arguments)]
fn claim_readiness_blockers(
    strict_mode: bool,
    source_commit: Option<&str>,
    run_id: Option<&str>,
    correlation_id: Option<&str>,
    ci_enforced: usize,
    ci_with_data: usize,
    ci_fail: usize,
    ci_no_data: usize,
    fail: usize,
    no_data: usize,
    data_contract_failures: usize,
) -> Vec<&'static str> {
    let mut blockers = BTreeSet::new();
    if !strict_mode {
        blockers.insert("strict_mode_disabled");
    }
    if source_commit.is_none() {
        blockers.insert("source_commit_unbound");
    }
    if run_id.is_none() {
        blockers.insert("run_id_missing");
    }
    if correlation_id.is_none() || run_id != correlation_id {
        blockers.insert("correlation_id_missing");
    }
    if ci_with_data != ci_enforced || ci_no_data != 0 {
        blockers.insert("ci_budget_data_missing");
    }
    if ci_fail != 0 {
        blockers.insert("ci_budget_failed");
    }
    if fail != 0 {
        blockers.insert("budget_failed");
    }
    if no_data != 0 {
        blockers.insert("budget_data_missing");
    }
    if data_contract_failures != 0 {
        blockers.insert("data_contract_failure");
    }
    blockers.into_iter().collect()
}

fn budget_definitions_value() -> Vec<Value> {
    BUDGETS
        .iter()
        .map(|budget| {
            json!({
                "name": budget.name,
                "category": budget.category,
                "metric": budget.metric,
                "unit": budget.unit,
                "threshold": budget.threshold,
                "comparison": budget.comparison,
                "ci_enforced": budget.ci_enforced,
                "methodology": budget.methodology,
            })
        })
        .collect()
}

struct BudgetSummaryLineage<'a> {
    generated_at: &'a str,
    source_commit: Option<&'a str>,
    run_id: Option<&'a str>,
    correlation_id: Option<&'a str>,
    strict_mode: bool,
}

fn benchmark_lineage_is_authoritative(lineage: &BudgetSummaryLineage<'_>) -> bool {
    lineage.strict_mode
        && lineage.source_commit.is_some()
        && lineage.run_id.is_some()
        && lineage.run_id == lineage.correlation_id
}

/// The "missing control" contract id for budgets whose v2 contract demands a
/// named measurement-control failure whenever their result carries no data.
///
/// Must stay in step with `perf_measurement_control_failure_ids` in
/// `tests/release_evidence_gate.rs`, which is the validator that reads these.
fn blocked_measurement_control_contract_id(budget_name: &str) -> Option<&'static str> {
    match budget_name {
        "binary_size_release" => Some("missing_binary_size_measurement_control"),
        "idle_memory_rss" => Some("missing_idle_rss_measurement_control"),
        "ext_cold_load_simple_p95" | "ext_cold_load_complex_p95" => {
            Some("missing_cold_load_measurement_control")
        }
        _ => None,
    }
}

fn blocked_sentinel_result(budget: &Budget) -> BudgetResult {
    BudgetResult {
        budget_name: budget.name.to_string(),
        category: budget.category.to_string(),
        threshold: budget.threshold,
        comparison: budget.comparison,
        unit: budget.unit.to_string(),
        actual: None,
        status: "NO_DATA".to_string(),
        source: "not evaluated: authoritative benchmark lineage is incomplete".to_string(),
        ci_enforced: budget.ci_enforced,
        failure_reason: None,
    }
}

fn evaluate_budget_report(
    root: &Path,
    lineage: &BudgetSummaryLineage<'_>,
) -> (Vec<BudgetResult>, Vec<DataContractFailure>) {
    if !benchmark_lineage_is_authoritative(lineage) {
        return (
            BUDGETS.iter().map(blocked_sentinel_result).collect(),
            // Name the missing measurement controls rather than returning no
            // failures at all. The v2 contract requires every data-less result
            // for a control-governed budget to carry one of its named control
            // failures (release_evidence_gate: "budget result {name} without
            // data lacks a named measurement-control failure"), so an empty
            // list made the blocked form unvalidatable — the generator could
            // not produce an artifact that both gates accepted. Without an
            // authoritative run these controls are genuinely absent, so saying
            // so is the accurate answer, and it can only add blocking reasons.
            BUDGETS
                .iter()
                .filter_map(|budget| {
                    blocked_measurement_control_contract_id(budget.name).map(|contract_id| {
                        DataContractFailure {
                            contract_id: contract_id.to_string(),
                            budget_name: Some(budget.name.to_string()),
                            detail:
                                "authoritative benchmark lineage is incomplete, so no measurement \
                                 control was captured for this budget"
                                    .to_string(),
                            remediation:
                                "re-run the benchmark with a correlation id and strict mode, then \
                                 regenerate the budget report"
                                    .to_string(),
                        }
                    })
                })
                .collect(),
        );
    }

    (
        BUDGETS
            .iter()
            .map(|budget| check_budget_with_strict_at_root(budget, true, root))
            .collect(),
        collect_data_contract_failures(root),
    )
}

fn budget_summary_value(
    lineage: &BudgetSummaryLineage<'_>,
    results: &[BudgetResult],
    data_contract_failures: &[DataContractFailure],
) -> Value {
    let pass_count = results
        .iter()
        .filter(|result| result.status == "PASS")
        .count();
    let fail_count = results
        .iter()
        .filter(|result| result.status == "FAIL")
        .count();
    let no_data_count = results
        .iter()
        .filter(|result| result.status == "NO_DATA")
        .count();
    let ci_enforced_count = BUDGETS.iter().filter(|budget| budget.ci_enforced).count();
    let ci_results = results
        .iter()
        .filter(|result| result.ci_enforced)
        .collect::<Vec<_>>();
    let ci_with_data_count = ci_results
        .iter()
        .filter(|result| result.actual.is_some())
        .count();
    let ci_fail_count = ci_results
        .iter()
        .filter(|result| result.status == "FAIL")
        .count();
    let ci_no_data_count = ci_results
        .iter()
        .filter(|result| result.status == "NO_DATA")
        .count();
    let readiness_blockers = claim_readiness_blockers(
        lineage.strict_mode,
        lineage.source_commit,
        lineage.run_id,
        lineage.correlation_id,
        ci_enforced_count,
        ci_with_data_count,
        ci_fail_count,
        ci_no_data_count,
        fail_count,
        no_data_count,
        data_contract_failures.len(),
    );
    let claims_authorized = readiness_blockers.is_empty();

    json!({
        "schema": "pi.perf.budget_summary.v2",
        "generated_at": lineage.generated_at,
        "source_commit": lineage.source_commit,
        "run_id": lineage.run_id,
        "correlation_id": lineage.correlation_id,
        "strict_mode": lineage.strict_mode,
        "total_budgets": BUDGETS.len(),
        "ci_enforced": ci_enforced_count,
        "ci_with_data": ci_with_data_count,
        "ci_fail": ci_fail_count,
        "ci_no_data": ci_no_data_count,
        "pass": pass_count,
        "fail": fail_count,
        "no_data": no_data_count,
        "data_contract_failures_count": data_contract_failures.len(),
        "failing_data_contracts": data_contract_failures,
        "budgets": budget_definitions_value(),
        "budget_results": results,
        "claim_readiness": {
            "status": if claims_authorized { "claim_ready" } else { "blocked" },
            "performance_claims_authorized": claims_authorized,
            "blocking_reason_codes": readiness_blockers,
        },
    })
}

fn classify_budget_status(budget: &Budget, actual: Option<f64>, strict: bool) -> &'static str {
    match actual {
        Some(val) => {
            if budget.comparison.passes(val, budget.threshold) {
                "PASS"
            } else {
                "FAIL"
            }
        }
        None if budget.ci_enforced && strict => "FAIL",
        None => "NO_DATA",
    }
}

fn artifact_age_hours(path: &Path) -> Option<f64> {
    if !path.is_file() {
        return None;
    }
    // Check if JSON file with embedded timestamp
    if path.extension().is_some_and(|ext| ext == "json") {
        if let Ok(content) = std::fs::read_to_string(path) {
            if let Ok(val) = serde_json::from_str::<Value>(&content) {
                if let Some(obj) = val.as_object() {
                    let ts_raw = obj
                        .get("generated_at")
                        .or_else(|| obj.get("timestamp"))
                        .or_else(|| obj.get("created_at"))
                        .and_then(Value::as_str);
                    if let Some(ts_str) = ts_raw {
                        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_str) {
                            let now = chrono::Utc::now();
                            let elapsed = (now - dt.with_timezone(&chrono::Utc)).num_milliseconds()
                                as f64
                                / 1000.0;
                            if elapsed < -300.0 {
                                return Some(f64::INFINITY);
                            }
                            return Some(elapsed / 3600.0);
                        }
                    }
                }
            }
        }
    }
    // Check if JSONL file with embedded timestamp on first non-empty line
    if path.extension().is_some_and(|ext| ext == "jsonl") {
        if let Ok(file) = std::fs::File::open(path) {
            use std::io::{BufRead, BufReader};
            let reader = BufReader::new(file);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                    if let Some(obj) = val.as_object() {
                        let ts_raw = obj
                            .get("timestamp")
                            .or_else(|| obj.get("generated_at"))
                            .or_else(|| obj.get("created_at"))
                            .and_then(Value::as_str);
                        if let Some(ts_str) = ts_raw {
                            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_str) {
                                let now = chrono::Utc::now();
                                let elapsed = (now - dt.with_timezone(&chrono::Utc))
                                    .num_milliseconds()
                                    as f64
                                    / 1000.0;
                                if elapsed < -300.0 {
                                    return Some(f64::INFINITY);
                                }
                                return Some(elapsed / 3600.0);
                            }
                        }
                    }
                }
                break;
            }
        }
    }
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let elapsed = SystemTime::now().duration_since(modified).ok()?;
    Some(elapsed.as_secs_f64() / 3600.0)
}

fn format_path_list(root: &Path, paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| display_source_path(root, path))
        .collect::<Vec<_>>()
        .join(", ")
}

fn evaluate_artifact_contract(
    root: &Path,
    paths: &[PathBuf],
    max_age_hours: f64,
) -> Option<String> {
    if paths.is_empty() {
        return Some("no artifact paths configured".to_string());
    }

    let existing: Vec<&PathBuf> = paths.iter().filter(|p| p.exists()).collect();
    if existing.is_empty() {
        return Some(format!(
            "missing artifacts; expected one of [{}]",
            format_path_list(root, paths)
        ));
    }

    let mut fresh_found = false;
    let mut stale_details = Vec::new();
    for path in existing {
        match artifact_age_hours(path) {
            Some(age_hours) if age_hours <= max_age_hours => {
                fresh_found = true;
            }
            Some(_) => {
                stale_details.push(format!("{} (stale)", display_source_path(root, path)));
            }
            None => {
                stale_details.push(format!(
                    "{} (mtime unavailable)",
                    display_source_path(root, path)
                ));
            }
        }
    }

    if fresh_found {
        None
    } else {
        Some(format!(
            "all candidate artifacts are stale/invalid (>{max_age_hours:.2}h): {}",
            stale_details.join(", ")
        ))
    }
}

fn budget_artifact_candidates(root: &Path, budget_name: &str) -> Vec<PathBuf> {
    match budget_name {
        "tool_call_latency_mean" | "tool_call_throughput_min" => {
            pijs_workload_candidate_paths(root)
        }
        "ext_cold_load_simple_p95" => cold_load_control_candidates(root),
        "startup_version_p95" => criterion_estimate_candidate_paths(
            root,
            "criterion/startup/version/warm/new/estimates.json",
        ),
        "context_graph_build_cold_p95" => {
            context_criterion_sample_candidate_paths(root, "graph_build_cold")
        }
        "context_graph_build_warm_p95" => {
            context_criterion_sample_candidate_paths(root, "graph_build_warm")
        }
        "context_incremental_update_p95" => {
            context_criterion_sample_candidate_paths(root, "incremental_update")
        }
        "context_planning_p95" => context_criterion_sample_candidate_paths(root, "planning"),
        "context_bundle_serialization_p95" => {
            context_criterion_sample_candidate_paths(root, "bundle_serialization")
        }
        "context_bundle_estimated_bytes_max" => context_intelligence_budget_candidate_paths(root),
        "policy_eval_p99" => collect_estimate_json_files_from_bases(&criterion_base_candidates(
            root,
            "criterion/ext_policy/evaluate",
        )),
        "idle_memory_rss" => idle_rss_control_candidates(root),
        "binary_size_release" => binary_size_control_candidates(root),
        "protocol_parse_p99" => collect_estimate_json_files_from_bases(&criterion_base_candidates(
            root,
            "criterion/ext_protocol/parse_and_validate",
        )),
        _ => Vec::new(),
    }
}

fn binary_size_release_override() -> Option<PathBuf> {
    std::env::var("PERF_RELEASE_BINARY_PATH")
        .ok()
        .map(|path| path.trim().to_owned())
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

fn build_binary_size_candidate_paths(
    target_dir: &Path,
    release_binary_override: Option<PathBuf>,
    _detected_profile: &str,
) -> Vec<PathBuf> {
    // Budget methodology is explicitly "ls -la target/release/pi (stripped)":
    // only the shipping release artifact (or an explicit override) is
    // admissible. Perf/debug/profile-specific pi builds are different binaries;
    // silently measuring them here recorded a 313.97MB false failure against
    // the 48MiB shipping budget when target/release/pi was absent
    // (bd-sog97.2). This mirrors tests/perf_regression.rs strictness:
    // "Budget methodology is explicitly release-only; do not fall back to
    // perf/debug."
    let mut paths = Vec::with_capacity(2);
    if let Some(path) = release_binary_override {
        paths.push(path);
    }
    paths.push(target_dir.join("release/pi"));

    let mut dedup = std::collections::HashSet::new();
    paths.retain(|path| dedup.insert(path.clone()));
    paths
}

fn binary_size_candidate_paths(root: &Path) -> Vec<PathBuf> {
    let detected_profile = pi::perf_build::detect_build_profile();
    let release_binary_override = if post_generation_mode_is_active() {
        None
    } else {
        binary_size_release_override()
    };
    let mut paths = Vec::new();
    for dir in perf_evidence_dirs(root) {
        paths.extend(build_binary_size_candidate_paths(
            &dir,
            release_binary_override.clone(),
            &detected_profile,
        ));
    }
    for dir in target_dir_candidates(root) {
        paths.extend(build_binary_size_candidate_paths(
            &dir,
            release_binary_override.clone(),
            &detected_profile,
        ));
    }
    dedup_paths(paths)
}

fn measurement_control_candidate_paths(
    root: &Path,
    env_override: &str,
    file_name: &str,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if root == project_root().as_path() {
        if !post_generation_mode_is_active() {
            if let Some(raw) = std::env::var_os(env_override)
                && let Some(path) = resolve_env_path(root, PathBuf::from(raw))
            {
                paths.push(path);
            }
        }
        paths.extend(
            perf_evidence_dirs(root)
                .into_iter()
                .map(|dir| dir.join("release_evidence").join(file_name)),
        );
    }
    paths.extend(
        target_dir_candidates(root)
            .into_iter()
            .map(|dir| dir.join("perf/release_evidence").join(file_name)),
    );
    dedup_paths(paths)
}

fn first_existing_control_path(candidates: &[PathBuf]) -> Result<&Path, MeasurementControlError> {
    candidates
        .iter()
        .find(|path| path.exists())
        .map(PathBuf::as_path)
        .ok_or_else(|| {
            MeasurementControlError::Missing(
                candidates
                    .first()
                    .cloned()
                    .unwrap_or_else(|| PathBuf::from("measurement-control.json")),
            )
        })
}

fn binary_size_control_candidates(root: &Path) -> Vec<PathBuf> {
    measurement_control_candidate_paths(
        root,
        "PERF_BINARY_SIZE_CONTROL_PATH",
        BINARY_SIZE_CONTROL_FILE,
    )
}

fn cold_load_control_candidates(root: &Path) -> Vec<PathBuf> {
    measurement_control_candidate_paths(root, "PERF_COLD_LOAD_CONTROL_PATH", COLD_LOAD_CONTROL_FILE)
}

fn post_generation_measurement_policy(
    root: &Path,
) -> Result<Option<PostGenerationEvidencePolicy>, MeasurementControlError> {
    post_generation_evidence_policy(root).map_err(|detail| {
        MeasurementControlError::Invalid(format!(
            "invalid post-generation evidence configuration: {detail}"
        ))
    })
}

fn validate_post_generation_measurement_lineage(
    policy: Option<&PostGenerationEvidencePolicy>,
    source_commit: &str,
    correlation_id: &str,
) -> Result<(), MeasurementControlError> {
    if let Some(policy) = policy
        && (source_commit != policy.expected_source_commit
            || correlation_id != policy.correlation_id)
    {
        return Err(MeasurementControlError::Invalid(format!(
            "measurement lineage does not match the post-generation package (source_commit={source_commit}, correlation_id={correlation_id})"
        )));
    }
    Ok(())
}

fn idle_rss_control_candidates(root: &Path) -> Vec<PathBuf> {
    measurement_control_candidate_paths(root, "PERF_IDLE_RSS_CONTROL_PATH", IDLE_RSS_CONTROL_FILE)
}

fn verify_binary_size_control_for_root(
    root: &Path,
) -> Result<VerifiedBinarySizeMeasurement, MeasurementControlError> {
    let policy = post_generation_measurement_policy(root)?;
    let candidates = binary_size_control_candidates(root);
    let relocated_binary_path = policy.as_ref().map(|policy| policy.root.join("release/pi"));
    let verified = verify_binary_size_measurement_control_with_relocated_artifact(
        first_existing_control_path(&candidates)?,
        relocated_binary_path.as_deref(),
    )?;
    validate_post_generation_measurement_lineage(
        policy.as_ref(),
        &verified.source_commit,
        &verified.correlation_id,
    )?;
    let admissible_binary = binary_size_candidate_paths(root)
        .into_iter()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .any(|path| path == verified.binary_path);
    if !admissible_binary {
        return Err(MeasurementControlError::Invalid(
            "binary_path is not the configured release/pi artifact".to_string(),
        ));
    }
    Ok(verified)
}

fn verify_cold_load_control_for_root(
    root: &Path,
    extension: &str,
) -> Result<VerifiedColdLoadMeasurement, MeasurementControlError> {
    let policy = post_generation_measurement_policy(root)?;
    let candidates = cold_load_control_candidates(root);
    let relative = format!("criterion/ext_load_init/load_init_cold/{extension}/new/estimates.json");
    let relocated_artifact_path = policy.as_ref().map(|policy| policy.root.join(&relative));
    let verified = verify_cold_load_measurement_control_with_relocated_artifact(
        first_existing_control_path(&candidates)?,
        extension,
        relocated_artifact_path.as_deref(),
    )?;
    validate_post_generation_measurement_lineage(
        policy.as_ref(),
        &verified.source_commit,
        &verified.correlation_id,
    )?;
    let admissible_artifact = criterion_estimate_candidate_paths(root, &relative)
        .into_iter()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .any(|path| path == verified.artifact_path);
    if !admissible_artifact {
        return Err(MeasurementControlError::Invalid(format!(
            "artifact_path is not the configured Criterion estimate for {extension}"
        )));
    }
    Ok(verified)
}

fn verify_idle_rss_control_for_root(
    root: &Path,
) -> Result<VerifiedIdleRssMeasurement, MeasurementControlError> {
    let policy = post_generation_measurement_policy(root)?;
    let candidates = idle_rss_control_candidates(root);
    let relocated_binary_path = policy.as_ref().map(|policy| policy.root.join("release/pi"));
    let verified = verify_idle_rss_measurement_control_with_relocated_artifact(
        first_existing_control_path(&candidates)?,
        relocated_binary_path.as_deref(),
    )?;
    validate_post_generation_measurement_lineage(
        policy.as_ref(),
        &verified.source_commit,
        &verified.correlation_id,
    )?;
    Ok(verified)
}

fn collect_estimate_json_files(base: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(base) else {
        return vec![base.to_path_buf()];
    };
    for entry in entries.flatten() {
        files.push(entry.path().join("new/estimates.json"));
    }
    files.sort();
    if files.is_empty() {
        files.push(base.to_path_buf());
    }
    files
}

fn collect_estimate_json_files_from_bases(bases: &[PathBuf]) -> Vec<PathBuf> {
    dedup_paths(
        bases
            .iter()
            .flat_map(|base| collect_estimate_json_files(base))
            .collect(),
    )
}

fn criterion_base_candidates(root: &Path, relative: &str) -> Vec<PathBuf> {
    let mut bases = evidence_dir_paths(root, &[relative]);
    for dir in target_dir_candidates(root) {
        bases.push(dir.join(relative));
    }
    dedup_paths(bases)
}

fn criterion_estimate_candidate_paths(root: &Path, relative: &str) -> Vec<PathBuf> {
    evidence_then_target_paths(root, &[relative], &[relative])
}

fn context_criterion_sample_relative(bench_name: &str) -> String {
    format!("criterion/semantic_context/{bench_name}/{CONTEXT_BENCH_CASE}/new/sample.json")
}

fn context_criterion_sample_candidate_paths(root: &Path, bench_name: &str) -> Vec<PathBuf> {
    let relative = context_criterion_sample_relative(bench_name);
    criterion_estimate_candidate_paths(root, &relative)
}

fn context_intelligence_budget_metric_key(budget_name: &str) -> Option<&'static str> {
    CONTEXT_INTELLIGENCE_BUDGET_METRICS
        .iter()
        .find_map(|(name, metric)| (*name).eq(budget_name).then_some(*metric))
}

fn context_intelligence_budget_candidate_paths(root: &Path) -> Vec<PathBuf> {
    if post_generation_mode_is_active() {
        return perf_evidence_dirs(root)
            .into_iter()
            .map(|dir| dir.join("context_intelligence/perf_budget.json"))
            .collect();
    }
    let mut paths = Vec::new();
    if let Ok(path) = std::env::var("PERF_CONTEXT_INTELLIGENCE_BUDGET_JSON") {
        let trimmed = path.trim();
        if !trimmed.is_empty()
            && let Some(path) = resolve_env_path(root, PathBuf::from(trimmed))
        {
            paths.push(path);
        }
    }
    for dir in perf_evidence_dirs(root) {
        paths.extend(context_intelligence_budget_candidate_paths_in_evidence_dir(
            &dir,
        ));
    }
    for dir in target_dir_candidates(root) {
        paths.extend(context_intelligence_budget_candidate_paths_in_target_dir(
            &dir,
        ));
    }
    paths.push(root.join("tests/perf/reports/context_intelligence_planner_budget.json"));
    dedup_paths(paths)
}

fn context_intelligence_budget_candidate_paths_in_target_dir(target_dir: &Path) -> Vec<PathBuf> {
    [
        "perf/context_intelligence_planner_budget.json",
        "perf/results/context_intelligence_planner_budget.json",
        "perf/context_intelligence/perf_budget.json",
    ]
    .into_iter()
    .map(|relative| target_dir.join(relative))
    .collect()
}

fn context_intelligence_budget_candidate_paths_in_evidence_dir(
    evidence_dir: &Path,
) -> Vec<PathBuf> {
    dedup_paths(
        [
            "context_intelligence_planner_budget.json",
            "results/context_intelligence_planner_budget.json",
            "perf/context_intelligence_planner_budget.json",
            "perf/results/context_intelligence_planner_budget.json",
            "context_intelligence/perf_budget.json",
            "perf/context_intelligence/perf_budget.json",
        ]
        .into_iter()
        .map(|relative| evidence_dir.join(relative))
        .collect(),
    )
}

fn extension_stratification_candidates(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if !post_generation_mode_is_active()
        && let Ok(path) = std::env::var("PERF_EXTENSION_STRATIFICATION_JSON")
    {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            paths.push(PathBuf::from(trimmed));
        }
    }
    paths.extend(evidence_then_target_paths(
        root,
        &[
            "extension_benchmark_stratification.json",
            "perf/extension_benchmark_stratification.json",
            "results/extension_benchmark_stratification.json",
            "perf/results/extension_benchmark_stratification.json",
        ],
        &[
            "perf/extension_benchmark_stratification.json",
            "perf/results/extension_benchmark_stratification.json",
        ],
    ));
    if !post_generation_mode_is_active() {
        paths.push(root.join("tests/perf/reports/extension_benchmark_stratification.json"));
    }
    dedup_paths(paths)
}

fn phase1_matrix_validation_candidates(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if !post_generation_mode_is_active()
        && let Ok(path) = std::env::var("PERF_PHASE1_MATRIX_VALIDATION_JSON")
    {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            paths.push(PathBuf::from(trimmed));
        }
    }
    paths.extend(evidence_then_target_paths(
        root,
        &[
            "phase1_matrix_validation.json",
            "results/phase1_matrix_validation.json",
            "perf/results/phase1_matrix_validation.json",
        ],
        &["perf/results/phase1_matrix_validation.json"],
    ));
    if !post_generation_mode_is_active() {
        paths.push(root.join("tests/perf/reports/phase1_matrix_validation.json"));
    }
    dedup_paths(paths)
}

fn first_existing_path(paths: &[PathBuf]) -> Option<PathBuf> {
    paths.iter().find(|p| p.exists()).cloned()
}

fn first_fresh_existing_path(paths: &[PathBuf], max_age_hours: f64) -> Option<PathBuf> {
    paths
        .iter()
        .find(|path| {
            path.exists()
                && artifact_age_hours(path).is_some_and(|age_hours| age_hours <= max_age_hours)
        })
        .cloned()
        .or_else(|| first_existing_path(paths))
}

fn is_positive_finite_metric(value: Option<f64>) -> bool {
    value.is_some_and(|v| v.is_finite() && v > 0.0)
}

fn phase1_artifact_attestation_is_valid(
    value: Option<&Value>,
    expected_path: Option<&str>,
) -> bool {
    let Some(attestation) = value.and_then(Value::as_object) else {
        return false;
    };
    if attestation.len() != 3
        || attestation.get("path").and_then(Value::as_str) != expected_path
        || attestation
            .get("size_bytes")
            .and_then(Value::as_u64)
            .is_none_or(|size| size == 0)
    {
        return false;
    }
    attestation
        .get("sha256")
        .and_then(Value::as_str)
        .is_some_and(|sha256| {
            sha256.len() == 64
                && sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        })
}

fn metric_state(value: Option<f64>) -> &'static str {
    match value {
        Some(v) if v.is_finite() && v > 0.0 => "valid",
        Some(v) if !v.is_finite() => "non_finite",
        Some(_) => "non_positive",
        None => "missing_or_non_numeric",
    }
}

const fn required_bool_state(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "true",
        Some(false) => "false",
        None => "missing_or_non_boolean",
    }
}

fn collect_full_e2e_rows(payload: &Value) -> Vec<&Value> {
    payload
        .get("layers")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |rows| {
            rows.iter()
                .filter(|row| {
                    matches!(
                        row.get("layer_id").and_then(Value::as_str),
                        Some("full_e2e_long_session")
                    )
                })
                .collect::<Vec<_>>()
        })
}

fn duplicate_full_e2e_failure(path: &Path, full_e2e_count: usize) -> Option<DataContractFailure> {
    (full_e2e_count > 1).then(|| DataContractFailure {
        contract_id: "missing_required_e2e_or_ratio_outputs".to_string(),
        budget_name: None,
        detail: format!(
            "duplicate full_e2e_long_session layers found (count={full_e2e_count}) in {}",
            path.display()
        ),
        remediation:
            "Emit exactly one full_e2e_long_session layer in extension_benchmark_stratification."
                .to_string(),
    })
}

fn required_e2e_metric_failure(
    path: &Path,
    full_e2e: Option<&Value>,
) -> Option<DataContractFailure> {
    let absolute_value = full_e2e
        .and_then(|row| row.pointer("/absolute_metrics/value"))
        .and_then(Value::as_f64);
    let node_ratio_value = full_e2e
        .and_then(|row| row.pointer("/relative_metrics/rust_vs_node_ratio"))
        .and_then(Value::as_f64);
    let bun_ratio_value = full_e2e
        .and_then(|row| row.pointer("/relative_metrics/rust_vs_bun_ratio"))
        .and_then(Value::as_f64);

    let absolute_valid = is_positive_finite_metric(absolute_value);
    let node_ratio_valid = is_positive_finite_metric(node_ratio_value);
    let bun_ratio_valid = is_positive_finite_metric(bun_ratio_value);

    (!absolute_valid || !node_ratio_valid || !bun_ratio_valid).then(|| DataContractFailure {
        contract_id: "missing_required_e2e_or_ratio_outputs".to_string(),
        budget_name: None,
        detail: format!(
            "full_e2e_long_session evidence has invalid required values (absolute_metrics.value={}, rust_vs_node_ratio={}, rust_vs_bun_ratio={}) in {}",
            metric_state(absolute_value),
            metric_state(node_ratio_value),
            metric_state(bun_ratio_value),
            path.display()
        ),
        remediation:
            "Emit full_e2e_long_session absolute latency and Rust-vs-Node/Bun ratios as finite positive numbers."
                .to_string(),
    })
}

fn cross_runtime_comparison_contract_failure(
    path: &Path,
    payload: &Value,
) -> Option<DataContractFailure> {
    const MATCHED_COMPARISON_BASIS: &str = "matched_legacy_pi_mono_extension_loader";
    const REQUIRED_LAYERS: [&str; 3] = [
        "cold_load_init",
        "per_call_dispatch_micro",
        "full_e2e_long_session",
    ];

    let mut observed_layer_contracts = BTreeMap::new();
    let mut duplicate_or_unexpected_layer = false;
    if let Some(layers) = payload.get("layers").and_then(Value::as_array) {
        for layer in layers {
            let Some(layer_id) = layer.get("layer_id").and_then(Value::as_str) else {
                duplicate_or_unexpected_layer = true;
                continue;
            };
            if !REQUIRED_LAYERS.contains(&layer_id)
                || observed_layer_contracts.contains_key(layer_id)
            {
                duplicate_or_unexpected_layer = true;
                continue;
            }
            let absolute = layer
                .pointer("/absolute_metrics/value")
                .and_then(Value::as_f64);
            let node_ratio = layer
                .pointer("/relative_metrics/rust_vs_node_ratio")
                .and_then(Value::as_f64);
            let bun_ratio = layer
                .pointer("/relative_metrics/rust_vs_bun_ratio")
                .and_then(Value::as_f64);
            let matched = is_positive_finite_metric(absolute)
                && is_positive_finite_metric(node_ratio)
                && is_positive_finite_metric(bun_ratio)
                && layer
                    .pointer("/relative_metrics/rust_vs_node_ratio_basis")
                    .and_then(Value::as_str)
                    == Some(MATCHED_COMPARISON_BASIS)
                && layer
                    .pointer("/relative_metrics/rust_vs_bun_ratio_basis")
                    .and_then(Value::as_str)
                    == Some(MATCHED_COMPARISON_BASIS)
                && layer.get("evidence_state").and_then(Value::as_str) == Some("measured")
                && layer.get("confidence").and_then(Value::as_str) == Some("high");
            observed_layer_contracts.insert(layer_id.to_string(), matched);
        }
    } else {
        duplicate_or_unexpected_layer = true;
    }
    let exact_layers_valid = !duplicate_or_unexpected_layer
        && observed_layer_contracts.len() == REQUIRED_LAYERS.len()
        && REQUIRED_LAYERS
            .iter()
            .all(|layer_id| observed_layer_contracts.get(*layer_id) == Some(&true));
    let contract_schema = payload
        .pointer("/claim_integrity/cross_runtime_comparison/contract_schema")
        .and_then(Value::as_str);
    let legacy_required = payload
        .pointer("/claim_integrity/cross_runtime_comparison/legacy_pi_mono_executed_required")
        .and_then(Value::as_bool);
    let exact_contract_required = payload
        .pointer(
            "/claim_integrity/cross_runtime_comparison/exact_workload_and_host_contract_required",
        )
        .and_then(Value::as_bool);
    let portable_shim_record_count = payload
        .pointer("/claim_integrity/cross_runtime_comparison/portable_shim_record_count")
        .and_then(Value::as_u64);
    let true_legacy_record_count = payload
        .pointer("/claim_integrity/cross_runtime_comparison/true_legacy_pi_mono_record_count")
        .and_then(Value::as_u64);
    let declared_layer_contracts = payload
        .pointer("/claim_integrity/cross_runtime_comparison/matched_layer_contracts")
        .and_then(Value::as_object);
    let declared_layers_valid = declared_layer_contracts.is_some_and(|declared| {
        declared.len() == REQUIRED_LAYERS.len()
            && REQUIRED_LAYERS.iter().all(|layer_id| {
                declared.get(*layer_id).and_then(Value::as_bool)
                    == observed_layer_contracts.get(*layer_id).copied()
                    && observed_layer_contracts.get(*layer_id) == Some(&true)
            })
    });

    let valid = exact_layers_valid
        && declared_layers_valid
        && contract_schema == Some("pi.perf.cross_runtime_comparison.v1")
        && legacy_required == Some(true)
        && exact_contract_required == Some(true)
        && portable_shim_record_count == Some(0)
        && true_legacy_record_count == Some(10);

    (!valid).then(|| DataContractFailure {
        contract_id: "invalid_cross_runtime_comparison_contract".to_string(),
        budget_name: None,
        detail: format!(
            "all three exact layers require finite positive absolute/Node/Bun values, evidence_state=measured, confidence=high, basis={MATCHED_COMPARISON_BASIS}, and matching declarations; source counts and comparison flags must also be canonical (observed_layers={observed_layer_contracts:?}, declared_layers={declared_layer_contracts:?}, contract_schema={contract_schema:?}, legacy_required={}, exact_contract_required={}, portable_count={portable_shim_record_count:?}, true_legacy_count={true_legacy_record_count:?}) in {}",
            required_bool_state(legacy_required),
            required_bool_state(exact_contract_required),
            path.display()
        ),
        remediation:
            "Regenerate ratios from an exact, same-host pi-mono comparison contract; portable callback shims are diagnostic-only."
                .to_string(),
    })
}

fn bun_killer_ratio_release_gate_failure(
    path: &Path,
    full_e2e: Option<&Value>,
) -> Option<DataContractFailure> {
    let bun_ratio_value = full_e2e
        .and_then(|row| row.pointer("/relative_metrics/rust_vs_bun_ratio"))
        .and_then(Value::as_f64);
    let bun_ratio_value = bun_ratio_value?;
    if !is_positive_finite_metric(Some(bun_ratio_value)) {
        // Non-positive/non-finite values are handled by required_e2e_metric_failure.
        return None;
    }
    (bun_ratio_value > BUN_KILLER_MAX_RUST_VS_BUN_RATIO).then(|| DataContractFailure {
        contract_id: "bun_killer_ratio_release_gate".to_string(),
        budget_name: None,
        detail: format!(
            "full_e2e_long_session rust_vs_bun_ratio={bun_ratio_value:.6} exceeds Bun-killer release gate <= {:.2} in {}",
            BUN_KILLER_MAX_RUST_VS_BUN_RATIO,
            path.display()
        ),
        remediation: format!(
            "Reduce full_e2e_long_session rust_vs_bun_ratio to <= {BUN_KILLER_MAX_RUST_VS_BUN_RATIO:.2} before release promotion."
        ),
    })
}

fn claim_integrity_guard_failure(path: &Path, payload: &Value) -> Option<DataContractFailure> {
    let global_claim_valid = payload
        .pointer("/claim_integrity/cherry_pick_guard/global_claim_valid")
        .and_then(Value::as_bool);
    let layer_coverage = [
        "cold_load_init",
        "per_call_dispatch_micro",
        "full_e2e_long_session",
    ]
    .map(|layer_id| {
        (
            layer_id,
            payload
                .pointer(&format!(
                    "/claim_integrity/cherry_pick_guard/layer_coverage/{layer_id}"
                ))
                .and_then(Value::as_bool),
        )
    });
    let invalidity_reasons_empty = payload
        .pointer("/claim_integrity/cherry_pick_guard/invalidity_reasons")
        .and_then(Value::as_array)
        .is_some_and(std::vec::Vec::is_empty);

    (global_claim_valid != Some(true)
        || layer_coverage
            .iter()
            .any(|(_, covered)| *covered != Some(true))
        || !invalidity_reasons_empty)
    .then(|| {
        DataContractFailure {
            contract_id: "invalid_claim_integrity_guard".to_string(),
            budget_name: None,
            detail: format!(
                "claim_integrity.cherry_pick_guard requires global_claim_valid=true, empty invalidity_reasons, and complete coverage for all required layers (global_claim_valid={}, layer_coverage={layer_coverage:?}, invalidity_reasons_empty={invalidity_reasons_empty}) in {}",
                required_bool_state(global_claim_valid),
                path.display()
            ),
            remediation:
                "Emit a recomputed global claim with empty invalidity_reasons and complete cold-load, per-call, and full-E2E coverage."
                    .to_string(),
        }
    })
}

fn microbench_only_claim_failure(path: &Path, payload: &Value) -> Option<DataContractFailure> {
    let invalidity_reasons = payload
        .pointer("/claim_integrity/cherry_pick_guard/invalidity_reasons")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        });

    invalidity_reasons
        .iter()
        .any(|reason| reason == "microbench_only_claim")
        .then(|| DataContractFailure {
            contract_id: "microbench_only_claim".to_string(),
            budget_name: None,
            detail: format!(
                "claim_integrity.cherry_pick_guard.invalidity_reasons contains microbench_only_claim in {}",
                path.display()
            ),
            remediation: "Provide full E2E matrix evidence before making global performance claims."
                .to_string(),
        })
}

// items_after_statements: the REQUIRED_* tables sit next to the checks they
// feed; hoisting them away from that context would hurt readability.
#[allow(clippy::too_many_lines, clippy::items_after_statements)]
fn evaluate_phase1_weighted_attribution_contract(
    root: &Path,
    max_age_hours: f64,
) -> Vec<DataContractFailure> {
    let mut failures = Vec::new();
    let candidates = phase1_matrix_validation_candidates(root);
    if let Some(detail) = evaluate_artifact_contract(root, &candidates, max_age_hours) {
        failures.push(DataContractFailure {
            contract_id: "missing_or_stale_phase1_matrix_validation_evidence".to_string(),
            budget_name: None,
            detail,
            remediation: "Generate fresh phase1_matrix_validation.json in the current perf run."
                .to_string(),
        });
        return failures;
    }

    let Some(path) = first_existing_path(&candidates) else {
        failures.push(DataContractFailure {
            contract_id: "invalid_phase1_matrix_validation_contract".to_string(),
            budget_name: None,
            detail: "phase1 matrix validation artifact not found".to_string(),
            remediation: "Emit phase1_matrix_validation.json before evaluating perf budgets."
                .to_string(),
        });
        return failures;
    };

    let Some(payload) = read_json_file(&path) else {
        failures.push(DataContractFailure {
            contract_id: "invalid_phase1_matrix_validation_contract".to_string(),
            budget_name: None,
            detail: format!("failed to parse JSON at {}", path.display()),
            remediation: "Write valid JSON for phase1_matrix_validation artifact.".to_string(),
        });
        return failures;
    };
    if let Err(detail) = validate_post_generation_record_lineage(root, &payload, true) {
        failures.push(DataContractFailure {
            contract_id: "invalid_post_generation_evidence_lineage".to_string(),
            budget_name: None,
            detail: format!("{detail} in {}", path.display()),
            remediation: "Regenerate the phase-1 matrix inside the current orchestrator run."
                .to_string(),
        });
    }

    let matrix_schema = payload.get("schema").and_then(Value::as_str);
    if matrix_schema != Some("pi.perf.phase1_matrix_validation.v1") {
        failures.push(DataContractFailure {
            contract_id: "invalid_phase1_matrix_validation_contract".to_string(),
            budget_name: None,
            detail: format!(
                "phase1 matrix schema must be pi.perf.phase1_matrix_validation.v1 (observed={}) in {}",
                matrix_schema.unwrap_or("missing_or_non_string"),
                path.display()
            ),
            remediation:
                "Set phase1_matrix_validation.schema to pi.perf.phase1_matrix_validation.v1."
                    .to_string(),
        });
    }

    let phase5_ready = payload
        .pointer("/consumption_contract/artifact_ready_for_phase5")
        .and_then(Value::as_bool);
    let regression_guards = payload.get("regression_guards").and_then(Value::as_object);
    let guard_statuses = ["memory", "correctness", "security"].map(|guard| {
        (
            guard,
            regression_guards
                .and_then(|guards| guards.get(guard))
                .and_then(Value::as_str),
        )
    });
    if phase5_ready != Some(true)
        || guard_statuses
            .iter()
            .any(|(_, status)| *status != Some("pass"))
    {
        failures.push(DataContractFailure {
            contract_id: "phase1_matrix_not_ready_for_phase5".to_string(),
            budget_name: None,
            detail: format!(
                "phase1 matrix requires artifact_ready_for_phase5=true and passing memory/correctness/security guards (ready={}, guards={guard_statuses:?}) in {}",
                phase5_ready.map_or("missing", |ready| if ready { "true" } else { "false" }),
                path.display()
            ),
            remediation: "Regenerate measured current-run matrix evidence with all regression guards passing before post-generation budget admission."
                .to_string(),
        });
    }

    let persistence_evidence = payload
        .pointer("/evidence_links/phase1_unit_and_fault_injection")
        .and_then(Value::as_object);
    let fault_manifest_path = persistence_evidence
        .and_then(|evidence| evidence.get("fault_injection_manifest_path"))
        .and_then(Value::as_str);
    let fault_summary_path = persistence_evidence
        .and_then(|evidence| evidence.get("fault_injection_summary_path"))
        .and_then(Value::as_str);
    let fault_manifest_valid = phase1_artifact_attestation_is_valid(
        persistence_evidence.and_then(|evidence| evidence.get("fault_injection_manifest")),
        fault_manifest_path,
    );
    let fault_summary_valid = phase1_artifact_attestation_is_valid(
        persistence_evidence.and_then(|evidence| evidence.get("fault_injection_summary")),
        fault_summary_path,
    );
    if fault_manifest_path.is_none()
        || fault_summary_path.is_none()
        || !fault_manifest_valid
        || !fault_summary_valid
    {
        failures.push(DataContractFailure {
            contract_id: "invalid_phase1_persistence_evidence_attestation".to_string(),
            budget_name: None,
            detail: format!(
                "phase1 matrix must bind persistence manifest and summary paths to exact SHA-256 and byte-size attestations (manifest_path_present={}, manifest_attestation_valid={fault_manifest_valid}, summary_path_present={}, summary_attestation_valid={fault_summary_valid}) in {}",
                fault_manifest_path.is_some(),
                fault_summary_path.is_some(),
                path.display()
            ),
            remediation: "Regenerate phase1_matrix_validation.json from directory-anchored persistence evidence reads."
                .to_string(),
        });
    }

    let required_evidence_contract = json!({
        "evidence_class": "measured",
        "confidence": "high",
        "eligible_for_regression_gate": true,
        "measurement_method": "wall_clock_observation",
        "measurement_boundary": "production_session_stage_instrumentation",
        "measurement_contract_version": "production_session_stage_instrumentation.v1"
    });
    const REQUIRED_PARTITIONS: [&str; 2] = ["matched-state", "realistic"];
    const REQUIRED_SESSION_SIZES: [u64; 5] = [100_000, 200_000, 500_000, 1_000_000, 5_000_000];
    const REQUIRED_STAGES: [&str; 4] = ["open_ms", "append_ms", "save_ms", "index_ms"];
    const REQUIRED_SWARM_GROUPS: [(&str, &[&str]); 6] = [
        ("latency_quantiles_ms", &["p50", "p95", "p99", "p999"]),
        ("queue_depth", &["p50", "p95", "p99", "p999", "max"]),
        ("resource_usage", &["rss_mb", "cpu_pct"]),
        (
            "component_breakdown_ms",
            &["tool", "provider", "extension", "session"],
        ),
        ("stage_breakdown_ms", &["open", "append", "save", "index"]),
        (
            "host_capacity",
            &["target_cpu_cores", "observed_cpu_cores", "mem_total_mb"],
        ),
    ];
    let expected_cell_keys = REQUIRED_PARTITIONS
        .iter()
        .flat_map(|partition| {
            REQUIRED_SESSION_SIZES
                .iter()
                .map(move |size| ((*partition).to_string(), *size))
        })
        .collect::<BTreeSet<_>>();
    let required_partitions_valid = payload
        .pointer("/matrix_requirements/required_partition_tags")
        .and_then(Value::as_array)
        .is_some_and(|values| {
            values.len() == REQUIRED_PARTITIONS.len()
                && values
                    .iter()
                    .zip(REQUIRED_PARTITIONS)
                    .all(|(value, expected)| value.as_str() == Some(expected))
        });
    let required_sizes_valid = payload
        .pointer("/matrix_requirements/required_session_message_sizes")
        .and_then(Value::as_array)
        .is_some_and(|values| {
            values.len() == REQUIRED_SESSION_SIZES.len()
                && values
                    .iter()
                    .zip(REQUIRED_SESSION_SIZES)
                    .all(|(value, expected)| value.as_u64() == Some(expected))
        });
    let required_cell_count = payload
        .pointer("/matrix_requirements/required_cell_count")
        .and_then(Value::as_u64);
    let mut matrix_contract_errors = Vec::new();
    if !required_partitions_valid
        || !required_sizes_valid
        || required_cell_count != Some(expected_cell_keys.len() as u64)
    {
        matrix_contract_errors.push("canonical matrix requirements mismatch".to_string());
    }
    let mut observed_cell_keys = BTreeSet::new();
    let mut observed_valid_matrix_cell_count = 0_u64;
    if let Some(matrix_cells) = payload.get("matrix_cells").and_then(Value::as_array) {
        if matrix_cells.len() != expected_cell_keys.len() {
            matrix_contract_errors.push(format!(
                "matrix cell count {} does not equal {}",
                matrix_cells.len(),
                expected_cell_keys.len()
            ));
        }
        for (index, cell) in matrix_cells.iter().enumerate() {
            let Some(cell_object) = cell.as_object() else {
                matrix_contract_errors.push(format!("matrix cell {index} is not an object"));
                continue;
            };
            let partition = cell_object
                .get("workload_partition")
                .and_then(Value::as_str);
            let session_messages = cell_object.get("session_messages").and_then(Value::as_u64);
            let Some((partition, session_messages)) = partition.zip(session_messages) else {
                matrix_contract_errors.push(format!("matrix cell {index} identity is invalid"));
                continue;
            };
            let cell_key = (partition.to_string(), session_messages);
            if !observed_cell_keys.insert(cell_key.clone()) {
                matrix_contract_errors.push(format!("matrix cell {index} duplicates {cell_key:?}"));
            }
            let missing_reasons_empty = cell_object
                .get("missing_reasons")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty);
            let stage = cell_object
                .get("stage_attribution")
                .and_then(Value::as_object);
            let stage_values = REQUIRED_STAGES.map(|stage_name| {
                stage
                    .and_then(|values| values.get(stage_name))
                    .and_then(Value::as_f64)
            });
            let stages_valid = stage_values
                .iter()
                .all(|value| value.is_some_and(|metric| metric.is_finite() && metric >= 0.0));
            let observed_stage_total =
                stages_valid.then(|| stage_values.iter().flatten().sum::<f64>());
            let reported_stage_total = stage
                .and_then(|values| values.get("total_stage_ms"))
                .and_then(Value::as_f64);
            let stage_total_valid = reported_stage_total.is_some_and(|reported| {
                reported.is_finite()
                    && reported > 0.0
                    && observed_stage_total.is_some_and(|observed| {
                        (reported - observed).abs() <= 1e-9 * observed.abs().max(1.0)
                    })
            });
            let primary_valid = cell_object
                .get("primary_e2e")
                .and_then(Value::as_object)
                .is_some_and(|primary| {
                    ["wall_clock_ms", "rust_vs_node_ratio", "rust_vs_bun_ratio"]
                        .iter()
                        .all(|field| {
                            primary
                                .get(*field)
                                .and_then(Value::as_f64)
                                .is_some_and(|metric| metric.is_finite() && metric > 0.0)
                        })
                });
            let swarm_valid = cell_object
                .get("swarm_metrics")
                .and_then(Value::as_object)
                .is_some_and(|swarm| {
                    swarm.len() == REQUIRED_SWARM_GROUPS.len()
                        && REQUIRED_SWARM_GROUPS.iter().all(|(group_name, fields)| {
                            swarm
                                .get(*group_name)
                                .and_then(Value::as_object)
                                .is_some_and(|group| {
                                    group.len() == fields.len()
                                        && fields.iter().all(|field| {
                                            group.get(*field).and_then(Value::as_f64).is_some_and(
                                                |metric| metric.is_finite() && metric >= 0.0,
                                            )
                                        })
                                })
                        })
                });
            let cell_valid = expected_cell_keys.contains(&cell_key)
                && cell_object.get("status").and_then(Value::as_str) == Some("pass")
                && missing_reasons_empty
                && stages_valid
                && stage_total_valid
                && primary_valid
                && swarm_valid;
            if cell_valid {
                observed_valid_matrix_cell_count += 1;
            } else {
                matrix_contract_errors.push(format!(
                    "matrix cell {index} is not complete measured pass evidence"
                ));
            }
        }
    } else {
        matrix_contract_errors.push("matrix_cells must be an array".to_string());
    }
    if observed_cell_keys != expected_cell_keys {
        matrix_contract_errors.push("matrix cell identity set mismatch".to_string());
    }
    if !matrix_contract_errors.is_empty() {
        failures.push(DataContractFailure {
            contract_id: "invalid_phase1_matrix_validation_contract".to_string(),
            budget_name: None,
            detail: format!(
                "phase1 matrix is not the exact complete measured Cartesian product ({matrix_contract_errors:?}) in {}",
                path.display()
            ),
            remediation: "Regenerate the exact matched-state/realistic 100k-5m matrix with passing stage, swarm, primary, and lineage evidence.".to_string(),
        });
    }
    let mut invalid_pass_cell_lineage = Vec::new();
    if let Some(matrix_cells) = payload.get("matrix_cells").and_then(Value::as_array) {
        let expected_evidence = required_evidence_contract
            .as_object()
            .expect("required evidence contract fixture must be an object");
        for (index, cell) in matrix_cells.iter().enumerate() {
            if cell.get("status").and_then(Value::as_str) != Some("pass") {
                continue;
            }
            let lineage = cell.get("lineage").and_then(Value::as_object);
            if expected_evidence.iter().any(|(field, expected)| {
                lineage.and_then(|value| value.get(field)) != Some(expected)
            }) {
                invalid_pass_cell_lineage.push(index);
            }
        }
    } else {
        invalid_pass_cell_lineage.push(usize::MAX);
    }
    if payload.pointer("/stage_summary/required_evidence_contract")
        != Some(&required_evidence_contract)
        || !invalid_pass_cell_lineage.is_empty()
    {
        failures.push(DataContractFailure {
            contract_id: "phase1_matrix_unmeasured_stage_evidence".to_string(),
            budget_name: None,
            detail: format!(
                "phase1 matrix requires the exact production stage evidence contract and measured lineage on every passing cell (invalid_pass_cell_indexes={invalid_pass_cell_lineage:?}) in {}",
                path.display()
            ),
            remediation: "Regenerate the Phase-1 matrix from production session-stage instrumentation; inferred or synthetic stage rows are not eligible for Phase-5 decisions."
                .to_string(),
        });
    }

    let Some(weighted) = payload
        .get("weighted_bottleneck_attribution")
        .and_then(Value::as_object)
    else {
        failures.push(DataContractFailure {
            contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
            budget_name: None,
            detail: format!(
                "phase1_matrix_validation.weighted_bottleneck_attribution must be an object in {}",
                path.display()
            ),
            remediation:
                "Emit weighted_bottleneck_attribution object with schema/status/lineage and outputs."
                    .to_string(),
        });
        return failures;
    };

    let weighted_schema = weighted.get("schema").and_then(Value::as_str);
    if weighted_schema != Some("pi.perf.phase1_weighted_bottleneck_attribution.v1") {
        failures.push(DataContractFailure {
            contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
            budget_name: None,
            detail: format!(
                "weighted_bottleneck_attribution.schema must be pi.perf.phase1_weighted_bottleneck_attribution.v1 (observed={}) in {}",
                weighted_schema.unwrap_or("missing_or_non_string"),
                path.display()
            ),
            remediation:
                "Set weighted_bottleneck_attribution.schema to pi.perf.phase1_weighted_bottleneck_attribution.v1."
                    .to_string(),
        });
    }

    let weighted_status = weighted.get("status").and_then(Value::as_str);
    if !matches!(weighted_status, Some("computed" | "missing")) {
        failures.push(DataContractFailure {
            contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
            budget_name: None,
            detail: format!(
                "weighted_bottleneck_attribution.status must be one of computed/missing (observed={}) in {}",
                weighted_status.unwrap_or("missing_or_non_string"),
                path.display()
            ),
            remediation:
                "Set weighted_bottleneck_attribution.status to computed or missing.".to_string(),
        });
    }

    let per_scale = weighted.get("per_scale").and_then(Value::as_array);
    if per_scale.is_none() {
        failures.push(DataContractFailure {
            contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
            budget_name: None,
            detail: format!(
                "weighted_bottleneck_attribution.per_scale must be an array in {}",
                path.display()
            ),
            remediation:
                "Emit weighted_bottleneck_attribution.per_scale as an array (empty only when status=missing)."
                    .to_string(),
        });
    }

    let global_ranking = weighted.get("global_ranking").and_then(Value::as_array);
    if global_ranking.is_none() {
        failures.push(DataContractFailure {
            contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
            budget_name: None,
            detail: format!(
                "weighted_bottleneck_attribution.global_ranking must be an array in {}",
                path.display()
            ),
            remediation:
                "Emit weighted_bottleneck_attribution.global_ranking as an array (empty only when status=missing)."
                    .to_string(),
        });
    }

    let Some(lineage) = weighted.get("lineage").and_then(Value::as_object) else {
        failures.push(DataContractFailure {
            contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
            budget_name: None,
            detail: format!(
                "weighted_bottleneck_attribution.lineage must be an object in {}",
                path.display()
            ),
            remediation:
                "Emit weighted_bottleneck_attribution.lineage with source_cell_count and valid_cell_count."
                    .to_string(),
        });
        return failures;
    };

    let source_cell_count = lineage.get("source_cell_count").and_then(Value::as_u64);
    let valid_cell_count = lineage.get("valid_cell_count").and_then(Value::as_u64);

    if source_cell_count.is_none() || valid_cell_count.is_none() {
        failures.push(DataContractFailure {
            contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
            budget_name: None,
            detail: format!(
                "weighted_bottleneck_attribution.lineage requires integer source_cell_count and valid_cell_count in {}",
                path.display()
            ),
            remediation:
                "Emit integer lineage.source_cell_count and lineage.valid_cell_count.".to_string(),
        });
        return failures;
    }

    let source_cell_count = source_cell_count.unwrap_or_default();
    let valid_cell_count = valid_cell_count.unwrap_or_default();
    if valid_cell_count > source_cell_count {
        failures.push(DataContractFailure {
            contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
            budget_name: None,
            detail: format!(
                "weighted_bottleneck_attribution.lineage.valid_cell_count ({valid_cell_count}) must be <= source_cell_count ({source_cell_count}) in {}",
                path.display()
            ),
            remediation:
                "Correct weighted_bottleneck_attribution.lineage counts to preserve valid<=source."
                    .to_string(),
        });
    }

    if let Some(matrix_cells) = payload.get("matrix_cells").and_then(Value::as_array) {
        let observed_source = matrix_cells.len() as u64;
        if source_cell_count != observed_source {
            failures.push(DataContractFailure {
                contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
                budget_name: None,
                detail: format!(
                    "weighted_bottleneck_attribution.lineage.source_cell_count ({source_cell_count}) must equal phase1_matrix_validation.matrix_cells length ({observed_source}) in {}",
                    path.display()
                ),
                remediation:
                    "Align weighted_bottleneck_attribution.lineage.source_cell_count with matrix_cells length."
                        .to_string(),
            });
        }
    }
    if valid_cell_count != observed_valid_matrix_cell_count {
        failures.push(DataContractFailure {
            contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
            budget_name: None,
            detail: format!(
                "weighted_bottleneck_attribution.lineage.valid_cell_count ({valid_cell_count}) must equal independently observed complete pass cells ({observed_valid_matrix_cell_count}) in {}",
                path.display()
            ),
            remediation:
                "Recompute weighted attribution only from exact complete measured matrix cells."
                    .to_string(),
        });
    }

    let per_scale_len = per_scale.map_or(0, Vec::len);
    let global_ranking_len = global_ranking.map_or(0, Vec::len);
    match weighted_status {
        Some("missing")
            if valid_cell_count != 0 || per_scale_len != 0 || global_ranking_len != 0 =>
        {
            failures.push(DataContractFailure {
                contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
                budget_name: None,
                detail: format!(
                    "weighted_bottleneck_attribution.status=missing requires lineage.valid_cell_count=0 and empty per_scale/global_ranking (observed valid_cell_count={valid_cell_count}, per_scale={per_scale_len}, global_ranking={global_ranking_len}) in {}",
                    path.display()
                ),
                remediation:
                    "When status=missing, set lineage.valid_cell_count=0 and emit empty per_scale/global_ranking arrays."
                        .to_string(),
            });
        }
        Some("computed")
            if valid_cell_count == 0 || per_scale_len == 0 || global_ranking_len == 0 =>
        {
            failures.push(DataContractFailure {
                contract_id: "invalid_weighted_bottleneck_attribution_contract".to_string(),
                budget_name: None,
                detail: format!(
                    "weighted_bottleneck_attribution.status=computed requires lineage.valid_cell_count>0 and non-empty per_scale/global_ranking (observed valid_cell_count={valid_cell_count}, per_scale={per_scale_len}, global_ranking={global_ranking_len}) in {}",
                    path.display()
                ),
                remediation:
                    "When status=computed, ensure lineage.valid_cell_count>0 with populated per_scale/global_ranking outputs."
                        .to_string(),
            });
        }
        _ => {}
    }

    failures
}

fn evaluate_required_e2e_ratio_contract(
    root: &Path,
    max_age_hours: f64,
) -> Vec<DataContractFailure> {
    let mut failures = Vec::new();
    let candidates = extension_stratification_candidates(root);
    if let Some(detail) = evaluate_artifact_contract(root, &candidates, max_age_hours) {
        failures.push(DataContractFailure {
            contract_id: "missing_or_stale_e2e_matrix_evidence".to_string(),
            budget_name: None,
            detail,
            remediation:
                "Generate fresh extension_benchmark_stratification.json in the current perf run."
                    .to_string(),
        });
        return failures;
    }

    let Some(path) = first_existing_path(&candidates) else {
        failures.push(DataContractFailure {
            contract_id: "missing_required_e2e_or_ratio_outputs".to_string(),
            budget_name: None,
            detail: "extension benchmark stratification artifact not found".to_string(),
            remediation:
                "Emit extension_benchmark_stratification.json before evaluating perf budgets."
                    .to_string(),
        });
        return failures;
    };

    let Some(payload) = read_json_file(&path) else {
        failures.push(DataContractFailure {
            contract_id: "invalid_e2e_matrix_evidence".to_string(),
            budget_name: None,
            detail: format!("failed to parse JSON at {}", path.display()),
            remediation: "Write valid JSON for extension_benchmark_stratification artifact."
                .to_string(),
        });
        return failures;
    };
    if let Err(detail) = validate_post_generation_record_lineage(root, &payload, true) {
        failures.push(DataContractFailure {
            contract_id: "invalid_post_generation_evidence_lineage".to_string(),
            budget_name: None,
            detail: format!("{detail} in {}", path.display()),
            remediation: "Regenerate extension stratification inside the current orchestrator run."
                .to_string(),
        });
    }

    let full_e2e_rows = collect_full_e2e_rows(&payload);
    if let Some(failure) = duplicate_full_e2e_failure(&path, full_e2e_rows.len()) {
        failures.push(failure);
    }
    if let Some(failure) = required_e2e_metric_failure(&path, full_e2e_rows.first().copied()) {
        failures.push(failure);
    }
    if let Some(failure) = cross_runtime_comparison_contract_failure(&path, &payload) {
        failures.push(failure);
    }
    if let Some(failure) =
        bun_killer_ratio_release_gate_failure(&path, full_e2e_rows.first().copied())
    {
        failures.push(failure);
    }
    if let Some(failure) = claim_integrity_guard_failure(&path, &payload) {
        failures.push(failure);
    }
    if let Some(failure) = microbench_only_claim_failure(&path, &payload) {
        failures.push(failure);
    }

    failures
}

fn context_intelligence_metric_value(payload: &Value, metric_key: &str) -> Option<f64> {
    let metric = payload
        .get("metrics")
        .and_then(Value::as_object)?
        .get(metric_key)?;
    ["p95_ms", "value_ms", "bytes", "value"]
        .into_iter()
        .find_map(|field| metric.get(field).and_then(Value::as_f64))
}

fn required_non_empty_string(payload: &Value, pointer: &str) -> bool {
    payload
        .pointer(pointer)
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
}

fn context_intelligence_failure(
    contract_id: &str,
    budget_name: Option<&str>,
    detail: impl Into<String>,
    remediation: &str,
) -> DataContractFailure {
    DataContractFailure {
        contract_id: contract_id.to_string(),
        budget_name: budget_name.map(str::to_string),
        detail: detail.into(),
        remediation: remediation.to_string(),
    }
}

fn load_context_intelligence_budget_payload(
    root: &Path,
    max_age_hours: f64,
) -> Result<(PathBuf, Value), DataContractFailure> {
    let candidates = context_intelligence_budget_candidate_paths(root);
    if let Some(detail) = evaluate_artifact_contract(root, &candidates, max_age_hours) {
        return Err(context_intelligence_failure(
            "missing_or_stale_context_intelligence_budget_evidence",
            None,
            detail,
            "Generate fresh context_intelligence_planner_budget.json in the current perf run.",
        ));
    }

    let Some(path) = first_fresh_existing_path(&candidates, max_age_hours) else {
        return Err(context_intelligence_failure(
            "invalid_context_intelligence_budget_contract",
            None,
            "context intelligence budget artifact not found",
            "Emit context_intelligence_planner_budget.json before evaluating perf budgets.",
        ));
    };

    let Some(payload) = read_json_file(&path) else {
        return Err(context_intelligence_failure(
            "invalid_context_intelligence_budget_contract",
            None,
            format!("failed to parse JSON at {}", path.display()),
            "Write valid JSON for context intelligence perf evidence.",
        ));
    };

    Ok((path, payload))
}

fn validate_context_intelligence_schema(
    failures: &mut Vec<DataContractFailure>,
    path: &Path,
    payload: &Value,
) {
    let schema = payload.get("schema").and_then(Value::as_str);
    if schema != Some(CONTEXT_INTELLIGENCE_PERF_SCHEMA) {
        failures.push(context_intelligence_failure(
            "invalid_context_intelligence_budget_contract",
            None,
            format!(
                "context intelligence budget schema must be {CONTEXT_INTELLIGENCE_PERF_SCHEMA} (observed={}) in {}",
                schema.unwrap_or("missing_or_non_string"),
                path.display()
            ),
            "Set context_intelligence_planner_budget.schema to the versioned perf contract.",
        ));
    }
}

fn validate_context_intelligence_environment(
    failures: &mut Vec<DataContractFailure>,
    path: &Path,
    payload: &Value,
) {
    for pointer in [
        "/environment/cargo_target_dir",
        "/environment/tmpdir",
        "/host/os",
        "/host/arch",
    ] {
        if !required_non_empty_string(payload, pointer) {
            failures.push(context_intelligence_failure(
                "invalid_context_intelligence_budget_contract",
                None,
                format!(
                    "context intelligence budget artifact missing non-empty {pointer} in {}",
                    path.display()
                ),
                "Emit CARGO_TARGET_DIR/TMPDIR and host fingerprint fields in the budget artifact.",
            ));
        }
    }
}

fn validate_context_intelligence_determinism(
    failures: &mut Vec<DataContractFailure>,
    path: &Path,
    payload: &Value,
) {
    let randomized_checked = payload
        .pointer("/determinism/randomized_file_order_checked")
        .and_then(Value::as_bool);
    let deterministic_match = payload
        .pointer("/determinism/matched")
        .and_then(Value::as_bool);
    if randomized_checked != Some(true) || deterministic_match != Some(true) {
        failures.push(context_intelligence_failure(
            "invalid_context_intelligence_determinism_contract",
            None,
            format!(
                "determinism requires randomized_file_order_checked=true and matched=true (randomized_file_order_checked={}, matched={}) in {}",
                required_bool_state(randomized_checked),
                required_bool_state(deterministic_match),
                path.display()
            ),
            "Replay the synthetic large workspace with randomized file order and record a matching bundle summary.",
        ));
    }
}

fn validate_context_intelligence_cache(
    failures: &mut Vec<DataContractFailure>,
    path: &Path,
    payload: &Value,
) {
    for field in CONTEXT_INTELLIGENCE_CACHE_FIELDS {
        let pointer = format!("/cache_hit_miss/{field}");
        if !required_non_empty_string(payload, &pointer) {
            failures.push(context_intelligence_failure(
                "invalid_context_intelligence_cache_contract",
                None,
                format!(
                    "context intelligence budget artifact missing non-empty cache_hit_miss.{field} in {}",
                    path.display()
                ),
                "Record cold, warm, and incremental cache hit/miss reasons in the budget artifact.",
            ));
        }
    }
}

fn validate_context_intelligence_metrics(
    failures: &mut Vec<DataContractFailure>,
    path: &Path,
    payload: &Value,
) {
    for &(budget_name, metric_key) in CONTEXT_INTELLIGENCE_BUDGET_METRICS {
        let metric_value = context_intelligence_metric_value(payload, metric_key);
        if !is_positive_finite_metric(metric_value) {
            failures.push(context_intelligence_failure(
                "invalid_context_intelligence_budget_metric",
                Some(budget_name),
                format!(
                    "context intelligence metric {metric_key} is {} in {}",
                    metric_state(metric_value),
                    path.display()
                ),
                "Emit every context-intelligence budget metric as a finite positive number.",
            ));
        }
    }
}

fn evaluate_context_intelligence_budget_contract(
    root: &Path,
    max_age_hours: f64,
) -> Vec<DataContractFailure> {
    let mut failures = Vec::new();
    let (path, payload) = match load_context_intelligence_budget_payload(root, max_age_hours) {
        Ok(payload) => payload,
        Err(failure) => return vec![failure],
    };
    if let Err(detail) = validate_post_generation_record_lineage(root, &payload, true) {
        failures.push(context_intelligence_failure(
            "invalid_post_generation_evidence_lineage",
            None,
            format!("{detail} in {}", path.display()),
            "Regenerate context-intelligence evidence inside the current orchestrator run.",
        ));
    }
    let context_run_id = payload.get("run_id").and_then(Value::as_str);
    let context_correlation_id = payload.get("correlation_id").and_then(Value::as_str);
    if context_run_id.is_none() || context_run_id != context_correlation_id {
        failures.push(context_intelligence_failure(
            "invalid_post_generation_evidence_lineage",
            None,
            format!(
                "context run_id must equal correlation_id (run_id={}, correlation_id={}) in {}",
                context_run_id.unwrap_or("missing_or_non_string"),
                context_correlation_id.unwrap_or("missing_or_non_string"),
                path.display()
            ),
            "Regenerate context-intelligence evidence inside one orchestrator run.",
        ));
    }

    validate_context_intelligence_schema(&mut failures, &path, &payload);
    validate_context_intelligence_environment(&mut failures, &path, &payload);
    validate_context_intelligence_determinism(&mut failures, &path, &payload);
    validate_context_intelligence_cache(&mut failures, &path, &payload);
    validate_context_intelligence_metrics(&mut failures, &path, &payload);
    failures
}

fn uses_release_measurement_control(budget_name: &str) -> bool {
    matches!(
        budget_name,
        "binary_size_release"
            | "idle_memory_rss"
            | "ext_cold_load_simple_p95"
            | "ext_cold_load_complex_p95"
    )
}

fn measurement_control_failure(
    contract_id: &str,
    budget_name: &str,
    error: &MeasurementControlError,
) -> DataContractFailure {
    DataContractFailure {
        contract_id: contract_id.to_string(),
        budget_name: Some(budget_name.to_string()),
        detail: error.to_string(),
        remediation: "Regenerate the measurement control and measured artifact in the same clean orchestrator run."
            .to_string(),
    }
}

fn evaluate_release_measurement_controls(root: &Path) -> Vec<DataContractFailure> {
    let mut failures = Vec::new();
    if let Err(error) = verify_binary_size_control_for_root(root) {
        let contract_id = match &error {
            MeasurementControlError::Missing(_) => "missing_binary_size_measurement_control",
            MeasurementControlError::Invalid(_) | MeasurementControlError::Noisy { .. } => {
                "invalid_binary_size_measurement_control"
            }
        };
        failures.push(measurement_control_failure(
            contract_id,
            "binary_size_release",
            &error,
        ));
    }
    if let Err(error) = verify_idle_rss_control_for_root(root) {
        let contract_id = match &error {
            MeasurementControlError::Missing(_) => "missing_idle_rss_measurement_control",
            MeasurementControlError::Invalid(_) | MeasurementControlError::Noisy { .. } => {
                "invalid_idle_rss_measurement_control"
            }
        };
        failures.push(measurement_control_failure(
            contract_id,
            "idle_memory_rss",
            &error,
        ));
    }
    for (extension, budget_name) in [
        ("hello", "ext_cold_load_simple_p95"),
        ("pirate", "ext_cold_load_complex_p95"),
    ] {
        if let Err(error) = verify_cold_load_control_for_root(root, extension) {
            let contract_id = match &error {
                MeasurementControlError::Missing(_) => "missing_cold_load_measurement_control",
                MeasurementControlError::Invalid(_) => "invalid_cold_load_measurement_control",
                MeasurementControlError::Noisy { .. } => "noisy_cold_load_measurement_control",
            };
            failures.push(measurement_control_failure(
                contract_id,
                budget_name,
                &error,
            ));
        }
    }
    failures
}

fn collect_data_contract_failures(root: &Path) -> Vec<DataContractFailure> {
    let max_age_hours = max_artifact_age_hours();
    let mut failures = Vec::new();

    for budget in BUDGETS.iter().filter(|budget| budget.ci_enforced) {
        if matches!(
            budget.name,
            "tool_call_latency_mean" | "tool_call_throughput_min"
        ) || uses_release_measurement_control(budget.name)
        {
            // PiJS selects one canonical artifact by precedence. Its dedicated
            // contract below binds freshness and parsing to that exact source.
            continue;
        }
        let candidates = budget_artifact_candidates(root, budget.name);
        if candidates.is_empty() {
            continue;
        }
        if let Some(detail) = evaluate_artifact_contract(root, &candidates, max_age_hours) {
            failures.push(DataContractFailure {
                contract_id: "missing_or_stale_budget_artifact".to_string(),
                budget_name: Some(budget.name.to_string()),
                detail,
                remediation: "Regenerate benchmark artifacts in the same CI/perf run before evaluating budgets."
                    .to_string(),
            });
        }
    }

    failures.extend(evaluate_release_measurement_controls(root));
    failures.extend(evaluate_required_e2e_ratio_contract(root, max_age_hours));
    failures.extend(evaluate_phase1_weighted_attribution_contract(
        root,
        max_age_hours,
    ));
    failures.extend(evaluate_context_intelligence_budget_contract(
        root,
        max_age_hours,
    ));
    failures.extend(evaluate_pijs_workload_gate_contract(root, max_age_hours));
    for failure in &mut failures {
        failure.detail = canonicalize_diagnostic_text(root, &failure.detail);
    }
    failures
}

fn check_budget(budget: &Budget) -> BudgetResult {
    check_budget_with_strict(budget, perf_strict_mode())
}

fn check_budget_with_strict(budget: &Budget, strict: bool) -> BudgetResult {
    let root = project_root();
    check_budget_with_strict_at_root(budget, strict, &root)
}

fn check_budget_with_strict_at_root(budget: &Budget, strict: bool, root: &Path) -> BudgetResult {
    // Try to find actual measurement for this budget
    let (actual, source) = match budget.name {
        "tool_call_latency_mean" => read_pijs_workload_mean_latency(root),
        "tool_call_throughput_min" => read_pijs_workload_throughput(root),
        "ext_cold_load_simple_p95" => read_criterion_load_time(root, "hello"),
        "ext_cold_load_complex_p95" => read_criterion_load_time(root, "pirate"),
        "ext_load_60_total" => read_total_load_time(root),
        "sustained_load_rss_growth" => read_stress_rss_growth(root),
        "startup_version_p95" => read_criterion_startup(root, "version"),
        "startup_full_agent_p95" => read_criterion_startup(root, "help"),
        "event_dispatch_p99" => read_scenario_runner_per_call(root, "event_dispatch"),
        "context_graph_build_cold_p95" => read_context_intelligence_budget_metric(
            root,
            "context_graph_build_cold_p95",
            Some("graph_build_cold"),
        ),
        "context_graph_build_warm_p95" => read_context_intelligence_budget_metric(
            root,
            "context_graph_build_warm_p95",
            Some("graph_build_warm"),
        ),
        "context_incremental_update_p95" => read_context_intelligence_budget_metric(
            root,
            "context_incremental_update_p95",
            Some("incremental_update"),
        ),
        "context_planning_p95" => {
            read_context_intelligence_budget_metric(root, "context_planning_p95", Some("planning"))
        }
        "context_bundle_serialization_p95" => read_context_intelligence_budget_metric(
            root,
            "context_bundle_serialization_p95",
            Some("bundle_serialization"),
        ),
        "context_bundle_estimated_bytes_max" => read_context_intelligence_budget_metric(
            root,
            "context_bundle_estimated_bytes_max",
            None,
        ),
        "policy_eval_p99" => read_criterion_policy_eval(root),
        "idle_memory_rss" => read_idle_memory_rss(root),
        "binary_size_release" => read_binary_size(root),
        "protocol_parse_p99" => read_criterion_protocol_parse(root),
        _ => (None, "no data source configured".to_string()),
    };

    let status = if actual.is_none() && uses_release_measurement_control(budget.name) {
        "NO_DATA"
    } else {
        classify_budget_status(budget, actual, strict)
    };
    let failure_reason = if status == "FAIL" && actual.is_none() && budget.ci_enforced && strict {
        Some("missing_measurement_data".to_string())
    } else {
        None
    };

    BudgetResult {
        budget_name: budget.name.to_string(),
        category: budget.category.to_string(),
        threshold: budget.threshold,
        comparison: budget.comparison,
        unit: budget.unit.to_string(),
        actual,
        status: status.to_string(),
        source,
        ci_enforced: budget.ci_enforced,
        failure_reason,
    }
}

fn require_pijs_string(record: &Value, field: &str, expected: &str) -> Result<(), String> {
    let observed = record.get(field).and_then(Value::as_str);
    if observed == Some(expected) {
        Ok(())
    } else {
        Err(format!(
            "{field} must equal {expected:?} (observed={observed:?})"
        ))
    }
}

fn require_pijs_perf_binary_path(record: &Value) -> Result<(), String> {
    let binary_path = record
        .get("binary_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "binary_path must be a non-empty string".to_string())?;
    let path = Path::new(binary_path);
    if !path.is_absolute() {
        return Err("binary_path must be absolute".to_string());
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err("binary_path must be normalized".to_string());
    }
    let binary_name = path.file_name().and_then(OsStr::to_str);
    let cargo_bench_name = binary_name
        .and_then(|name| name.strip_prefix("pijs_workload-"))
        .is_some_and(|disambiguator| {
            let valid_hash = disambiguator.len() == 16
                && disambiguator
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
            if !valid_hash {
                return false;
            }
            let parent = path.parent();
            let in_deps = parent.and_then(Path::file_name).and_then(OsStr::to_str) == Some("deps");
            let in_build_out = parent.and_then(Path::file_name).and_then(OsStr::to_str)
                == Some("out")
                && parent
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .and_then(OsStr::to_str)
                    == Some(disambiguator)
                && parent
                    .and_then(Path::parent)
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .and_then(OsStr::to_str)
                    == Some("pi_agent_rust")
                && parent
                    .and_then(Path::parent)
                    .and_then(Path::parent)
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .and_then(OsStr::to_str)
                    == Some("build");
            in_deps || in_build_out
        });
    if binary_name != Some("pijs_workload") && !cargo_bench_name {
        return Err(format!(
            "binary_path must identify the pijs_workload executable or its CargoBench perf/deps or perf/build artifact (observed={binary_path:?})"
        ));
    }
    let derived_profile = profile_from_target_path(path);
    if derived_profile.as_deref() != Some("perf") {
        return Err(format!(
            "binary_path must resolve to Cargo profile \"perf\" (observed={binary_path:?}, derived_profile={derived_profile:?})"
        ));
    }
    require_pijs_string(record, "executable_build_profile", "perf")?;
    let policy = post_generation_evidence_policy(&project_root())?;
    let observed_path = policy.as_ref().map_or_else(
        || path.to_path_buf(),
        |policy| policy.root.join("perf/examples/pijs_workload"),
    );
    let observed_metadata = std::fs::symlink_metadata(&observed_path)
        .map_err(|err| format!("binary_path must resolve to staged executable bytes: {err}"))?;
    if observed_metadata.file_type().is_symlink() || !observed_metadata.is_file() {
        return Err("binary_path must resolve to a regular non-symlink file".to_string());
    }
    let canonical_path = std::fs::canonicalize(&observed_path)
        .map_err(|err| format!("binary_path must resolve to an existing executable: {err}"))?;
    if canonical_path != observed_path {
        return Err(format!(
            "resolved binary_path must be canonical (observed={:?}, canonical={:?})",
            observed_path.display().to_string(),
            canonical_path.display().to_string()
        ));
    }
    let claimed_sha256 = record
        .get("binary_sha256")
        .and_then(Value::as_str)
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| "binary_sha256 must be a 64-character hexadecimal string".to_string())?;
    let observed_sha256 = sha256_file(&observed_path)
        .map_err(|err| format!("failed to hash resolved binary_path {binary_path:?}: {err}"))?;
    if claimed_sha256 != observed_sha256 {
        return Err(format!(
            "binary_sha256 does not match binary_path (claimed={claimed_sha256}, observed={observed_sha256})"
        ));
    }
    Ok(())
}

fn validate_pijs_gate_classification(record: &Value) -> Result<(), String> {
    for (field, expected) in [
        ("schema", "pi.perf.workload.v1"),
        ("tool", "pijs_workload"),
        ("scenario", "tool_call_roundtrip"),
        ("runtime_engine", "quickjs"),
        ("build_profile", "perf"),
        ("build_fingerprint_contract", BUILD_FINGERPRINT_CONTRACT),
        ("compiled_profile_family", "release"),
        ("compiled_opt_level", "3"),
        ("compiled_debug", "true"),
        ("evidence_class", "measured"),
        ("confidence", "high"),
        ("measurement_method", "wall_clock_observation"),
        ("measurement_boundary", "production_extension_manager"),
        (
            "measurement_contract_version",
            "production_extension_manager.v1",
        ),
        ("disk_cache_policy", "disabled"),
        ("host_page_cache_policy", "not_applicable_measured_region"),
        ("allocator_requested", "system"),
        ("allocator_request_source", "env"),
        ("allocator_effective", "system"),
    ] {
        require_pijs_string(record, field, expected)?;
    }

    if record
        .get("eligible_for_regression_gate")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err("eligible_for_regression_gate must equal true".to_string());
    }
    if record
        .get("build_profile_verified")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err("build_profile_verified must equal true".to_string());
    }
    for field in ["build_fingerprint_verified", "executable_profile_verified"] {
        if record.get(field).and_then(Value::as_bool) != Some(true) {
            return Err(format!("{field} must equal true"));
        }
    }
    if record.get("debug_assertions").and_then(Value::as_bool) != Some(false) {
        return Err("debug_assertions must equal false".to_string());
    }
    Ok(())
}

fn validate_pijs_gate_build(record: &Value) -> Result<Vec<&str>, String> {
    require_pijs_perf_binary_path(record)?;

    if !matches_canonical_perf_build_fingerprint(
        record
            .get("compiled_profile_family")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        record
            .get("compiled_opt_level")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        record
            .get("compiled_debug")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    ) {
        return Err(
            "compiled Cargo settings do not match the canonical perf fingerprint".to_string(),
        );
    }
    let compiled_features = record
        .get("compiled_features")
        .and_then(Value::as_array)
        .ok_or_else(|| "compiled_features must be an array".to_string())?
        .iter()
        .map(|feature| {
            feature
                .as_str()
                .ok_or_else(|| "compiled_features entries must be strings".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !matches_canonical_pijs_perf_features(&compiled_features) {
        return Err(format!(
            "compiled_features must equal canonical shipping feature set {CANONICAL_PIJS_PERF_FEATURES:?} (observed={compiled_features:?})"
        ));
    }
    if record
        .get("allocator_fallback_reason")
        .is_some_and(|value| !value.is_null())
    {
        return Err(
            "allocator_fallback_reason must be null for the canonical system lane".to_string(),
        );
    }
    Ok(compiled_features)
}

fn validate_pijs_gate_lineage(record: &Value, compiled_features: &[&str]) -> Result<(), String> {
    if record.get("source_dirty").and_then(Value::as_bool) != Some(false) {
        return Err("source_dirty must equal false".to_string());
    }
    let source_commit = record
        .get("source_commit")
        .and_then(Value::as_str)
        .filter(|value| value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| "source_commit must be a full 40-character Git SHA".to_string())?;
    if source_commit.bytes().all(|byte| byte == b'0') {
        return Err("source_commit must not be the all-zero Git SHA".to_string());
    }
    let run_id = record
        .get("run_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "run_id must be a non-empty string".to_string())?;
    let correlation_id = record
        .get("correlation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "correlation_id must be a non-empty string".to_string())?;
    if run_id != correlation_id {
        return Err("run_id and correlation_id must be identical".to_string());
    }
    let binary_path = record["binary_path"]
        .as_str()
        .expect("validated binary_path");
    let binary_sha256 = record["binary_sha256"]
        .as_str()
        .expect("validated binary_sha256");
    let expected_config_hash = benchmark_provenance_config_hash(&BenchmarkProvenance {
        source_commit,
        source_dirty: false,
        build_profile: "perf",
        executable_build_profile: "perf",
        verification: BenchmarkBuildVerification {
            executable_profile: true,
            build_fingerprint: true,
            build_profile: true,
        },
        build_fingerprint_contract: BUILD_FINGERPRINT_CONTRACT,
        compiled_profile_family: "release",
        compiled_opt_level: "3",
        compiled_debug: "true",
        compiled_features,
        binary_path,
        binary_sha256,
        debug_assertions: false,
    });
    let claimed_config_hash = record
        .get("config_hash")
        .and_then(Value::as_str)
        .ok_or_else(|| "config_hash must be a string".to_string())?;
    if claimed_config_hash != expected_config_hash {
        return Err(format!(
            "config_hash does not match asserted provenance (claimed={claimed_config_hash}, expected={expected_config_hash})"
        ));
    }
    validate_post_generation_record_lineage(&project_root(), record, true)?;
    Ok(())
}

fn validate_pijs_gate_workload_shape(
    record: &Value,
    expected_tool_calls: u64,
) -> Result<(), String> {
    let iterations = record
        .get("iterations")
        .and_then(Value::as_u64)
        .ok_or_else(|| "iterations must be an integer".to_string())?;
    if iterations != PIJS_REGRESSION_GATE_ITERATIONS {
        return Err(format!(
            "iterations must equal {PIJS_REGRESSION_GATE_ITERATIONS} (observed={iterations})"
        ));
    }
    let tool_calls = record
        .get("tool_calls_per_iteration")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| "tool_calls_per_iteration must be a positive integer".to_string())?;
    if tool_calls != expected_tool_calls {
        return Err(format!(
            "tool_calls_per_iteration must equal {expected_tool_calls} (observed={tool_calls})"
        ));
    }
    let total_calls = record
        .get("total_calls")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| "total_calls must be a positive integer".to_string())?;
    let expected_total = iterations
        .checked_mul(tool_calls)
        .ok_or_else(|| "iterations * tool_calls_per_iteration overflows u64".to_string())?;
    if total_calls != expected_total {
        return Err(format!(
            "total_calls must equal iterations * tool_calls_per_iteration ({expected_total}); observed={total_calls}"
        ));
    }
    Ok(())
}

fn validate_pijs_gate_record(record: &Value, expected_tool_calls: u64) -> Result<(), String> {
    validate_pijs_gate_classification(record)?;
    let compiled_features = validate_pijs_gate_build(record)?;
    validate_pijs_gate_lineage(record, &compiled_features)?;
    validate_pijs_gate_workload_shape(record, expected_tool_calls)
}

fn require_positive_pijs_float(record: &Value, field: &str) -> Result<f64, String> {
    record
        .get(field)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(|| format!("{field} must contain a finite positive metric"))
}

fn pijs_float_matches(claimed: f64, derived: f64) -> bool {
    let serialization_tolerance = derived.abs().max(1.0) * f64::EPSILON * 16.0;
    (claimed - derived).abs() <= serialization_tolerance
}

fn derive_and_validate_pijs_metrics(record: &Value) -> Result<(f64, f64), String> {
    let total_calls = record
        .get("total_calls")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| "total_calls must be a positive integer".to_string())?;
    let elapsed_us = record
        .get("elapsed_us")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| "elapsed_us must be a positive integer".to_string())?;
    let elapsed_us_f64 = require_positive_pijs_float(record, "elapsed_us_f64")?;
    let elapsed_us_lower_bound = elapsed_us as f64;
    let elapsed_us_upper_bound = elapsed_us
        .checked_add(1)
        .map(|value| value as f64)
        .ok_or_else(|| "elapsed_us is too large to validate its floating-point pair".to_string())?;
    if elapsed_us_f64 < elapsed_us_lower_bound || elapsed_us_f64 >= elapsed_us_upper_bound {
        return Err(format!(
            "elapsed_us must equal floor(elapsed_us_f64) (elapsed_us={elapsed_us}, elapsed_us_f64={elapsed_us_f64})"
        ));
    }

    let total_calls_f64 = total_calls as f64;
    let derived_mean_latency = elapsed_us_f64 / total_calls_f64;
    let claimed_mean_latency = require_positive_pijs_float(record, "per_call_us_f64")?;
    if !pijs_float_matches(claimed_mean_latency, derived_mean_latency) {
        return Err(format!(
            "per_call_us_f64 is inconsistent with elapsed_us_f64 / total_calls (claimed={claimed_mean_latency}, derived={derived_mean_latency})"
        ));
    }

    let claimed_integer_latency = record
        .get("per_call_us")
        .and_then(Value::as_u64)
        .ok_or_else(|| "per_call_us must be an integer".to_string())?;
    let expected_integer_latency = elapsed_us / total_calls;
    if claimed_integer_latency != expected_integer_latency {
        return Err(format!(
            "per_call_us must equal elapsed_us / total_calls with integer truncation ({expected_integer_latency}); observed={claimed_integer_latency}"
        ));
    }

    let claimed_throughput = record
        .get("calls_per_sec")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| "calls_per_sec must be a positive integer".to_string())?;
    let expected_throughput = u128::from(total_calls)
        .checked_mul(1_000_000)
        .ok_or_else(|| "total_calls * 1_000_000 overflows u128".to_string())?
        / u128::from(elapsed_us);
    if u128::from(claimed_throughput) != expected_throughput {
        return Err(format!(
            "calls_per_sec must equal total_calls * 1_000_000 / elapsed_us with integer truncation ({expected_throughput}); observed={claimed_throughput}"
        ));
    }

    let derived_throughput = total_calls_f64 * 1_000_000.0 / elapsed_us_f64;
    Ok((derived_mean_latency, derived_throughput))
}

fn validate_pijs_timestamp(
    record: &Value,
    max_age_hours: f64,
) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let raw = record
        .get("timestamp")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "timestamp must be a non-empty RFC3339 string".to_string())?;
    let timestamp = chrono::DateTime::parse_from_rfc3339(raw)
        .map_err(|err| format!("timestamp must be valid RFC3339: {err}"))?
        .with_timezone(&chrono::Utc);
    let age = chrono::Utc::now().signed_duration_since(timestamp);
    if age < chrono::TimeDelta::minutes(-5) {
        return Err("timestamp is more than five minutes in the future".to_string());
    }
    let max_age_ms = max_age_hours * 60.0 * 60.0 * 1_000.0;
    if age.num_milliseconds() as f64 > max_age_ms {
        return Err(format!("timestamp is stale (maximum {max_age_hours:.2}h)"));
    }
    Ok(timestamp)
}

#[derive(Debug, Clone)]
struct ValidatedPijsGatePair {
    mean_latency_us: f64,
    throughput_calls_per_sec: f64,
}

fn validate_pijs_gate_pair(
    events: &[Value],
    max_age_hours: f64,
) -> Result<ValidatedPijsGatePair, String> {
    let mut admitted = Vec::new();
    for event in events.iter().filter(|event| {
        event
            .get("eligible_for_regression_gate")
            .and_then(Value::as_bool)
            == Some(true)
    }) {
        let tool_calls = event
            .get("tool_calls_per_iteration")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                "eligible PiJS record tool_calls_per_iteration must be an integer".to_string()
            })?;
        if !matches!(tool_calls, 1 | 10) {
            return Err(format!(
                "eligible PiJS record uses unsupported tool_calls_per_iteration={tool_calls}"
            ));
        }
        validate_pijs_gate_record(event, tool_calls)?;
        let metrics = derive_and_validate_pijs_metrics(event)?;
        let timestamp = validate_pijs_timestamp(event, max_age_hours)?;
        admitted.push((tool_calls, event, metrics, timestamp));
    }

    if admitted.len() != 2 {
        return Err(format!(
            "PiJS regression gate requires exactly two eligible records (one 1-call lane and one 10-call lane); observed {}",
            admitted.len()
        ));
    }
    admitted.sort_by_key(|(tool_calls, ..)| *tool_calls);
    if admitted[0].0 != 1 || admitted[1].0 != 10 {
        return Err(
            "PiJS regression gate requires exactly one 1-call lane and one 10-call lane"
                .to_string(),
        );
    }

    let latency_record = admitted[0].1;
    let throughput_record = admitted[1].1;
    for field in [
        "run_id",
        "correlation_id",
        "source_commit",
        "binary_path",
        "binary_sha256",
        "build_fingerprint_contract",
        "config_hash",
        "compiled_profile_family",
        "compiled_opt_level",
        "compiled_debug",
        "allocator_requested",
        "allocator_effective",
    ] {
        if latency_record.get(field) != throughput_record.get(field) {
            return Err(format!("PiJS 1-call and 10-call lanes must share {field}"));
        }
    }
    if latency_record.get("compiled_features") != throughput_record.get("compiled_features") {
        return Err("PiJS 1-call and 10-call lanes must share compiled_features".to_string());
    }
    let timestamp_span = admitted[1].3.signed_duration_since(admitted[0].3).abs();
    if timestamp_span > chrono::TimeDelta::minutes(15) {
        return Err("PiJS lane timestamps must be within 15 minutes of one another".to_string());
    }

    Ok(ValidatedPijsGatePair {
        mean_latency_us: admitted[0].2.0,
        throughput_calls_per_sec: admitted[1].2.1,
    })
}

fn read_pijs_gate_pair(root: &Path, max_age_hours: f64) -> (Option<ValidatedPijsGatePair>, String) {
    let (events, source) = match load_pijs_workload_artifact(root) {
        PijsWorkloadArtifact::Missing => {
            return (None, "no pijs_workload data".to_string());
        }
        PijsWorkloadArtifact::Invalid { source, detail, .. } => {
            return (
                None,
                format!("invalid pijs_workload artifact {source}: {detail}"),
            );
        }
        PijsWorkloadArtifact::Loaded {
            path,
            source,
            events,
        } => {
            if let Err(detail) = validate_selected_pijs_freshness(&path, &source, max_age_hours) {
                return (None, detail);
            }
            (events, source)
        }
    };
    match validate_pijs_gate_pair(&events, max_age_hours) {
        Ok(pair) => (Some(pair), source),
        Err(detail) => (
            None,
            format!("no admissible pijs_workload pair in {source}: {detail}"),
        ),
    }
}

fn read_pijs_workload_mean_latency(root: &Path) -> (Option<f64>, String) {
    let (pair, source) = read_pijs_gate_pair(root, max_artifact_age_hours());
    (pair.map(|pair| pair.mean_latency_us), source)
}

fn read_pijs_workload_throughput(root: &Path) -> (Option<f64>, String) {
    let (pair, source) = read_pijs_gate_pair(root, max_artifact_age_hours());
    (pair.map(|pair| pair.throughput_calls_per_sec), source)
}

fn evaluate_pijs_workload_gate_contract(
    root: &Path,
    max_age_hours: f64,
) -> Vec<DataContractFailure> {
    let (contract_id, detail, remediation) = match load_pijs_workload_artifact(root) {
        PijsWorkloadArtifact::Missing => (
            "missing_or_stale_budget_artifact",
            format!(
                "missing artifacts; expected one of [{}]",
                format_path_list(root, &pijs_workload_candidate_paths(root))
            ),
            "Generate the canonical PiJS workload artifact in the current perf run.".to_string(),
        ),
        PijsWorkloadArtifact::Invalid { source, detail } => (
            "invalid_pijs_workload_artifact",
            format!("invalid selected artifact {source}: {detail}"),
            "Regenerate the selected PiJS JSONL artifact; every nonblank line must be valid JSON."
                .to_string(),
        ),
        PijsWorkloadArtifact::Loaded {
            path,
            source,
            events,
        } => {
            if let Err(detail) = validate_selected_pijs_freshness(&path, &source, max_age_hours) {
                (
                    "missing_or_stale_budget_artifact",
                    detail,
                    "Regenerate the selected PiJS workload artifact in the current perf run."
                        .to_string(),
                )
            } else if let Err(detail) = validate_pijs_gate_pair(&events, max_age_hours) {
                (
                    "ineligible_pijs_workload_artifact",
                    format!("no admissible PiJS pair in {source}: {detail}"),
                    format!(
                        "Generate one same-run pair of exactly {PIJS_REGRESSION_GATE_ITERATIONS}-iteration canonical perf-profile QuickJS measurements through the production extension manager."
                    ),
                )
            } else {
                return Vec::new();
            }
        }
    };

    ["tool_call_latency_mean", "tool_call_throughput_min"]
        .into_iter()
        .map(|budget_name| DataContractFailure {
            contract_id: contract_id.to_string(),
            budget_name: Some(budget_name.to_string()),
            detail: detail.clone(),
            remediation: remediation.clone(),
        })
        .collect()
}

#[derive(Debug)]
enum PijsWorkloadArtifact {
    Missing,
    Invalid {
        source: String,
        detail: String,
    },
    Loaded {
        path: PathBuf,
        source: String,
        events: Vec<Value>,
    },
}

fn load_pijs_workload_artifact(root: &Path) -> PijsWorkloadArtifact {
    for path in pijs_workload_candidate_paths(root) {
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                let source = display_source_path(root, &path);
                return PijsWorkloadArtifact::Invalid {
                    source,
                    detail: format!("could not read selected artifact: {err}"),
                };
            }
        };
        let source = display_source_path(root, &path);
        let mut events = Vec::new();
        for (line_index, line) in content.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str(line) {
                Ok(event) => events.push(event),
                Err(err) => {
                    return PijsWorkloadArtifact::Invalid {
                        source,
                        detail: format!("line {} is not valid JSON: {err}", line_index + 1),
                    };
                }
            }
        }
        if events.is_empty() {
            return PijsWorkloadArtifact::Invalid {
                source,
                detail: "artifact contains no nonblank JSON records".to_string(),
            };
        }
        return PijsWorkloadArtifact::Loaded {
            path,
            source,
            events,
        };
    }
    PijsWorkloadArtifact::Missing
}

fn validate_selected_pijs_freshness(
    path: &Path,
    source: &str,
    max_age_hours: f64,
) -> Result<(), String> {
    match artifact_age_hours(path) {
        Some(age_hours) if age_hours <= max_age_hours => Ok(()),
        Some(_) => Err(format!(
            "selected artifact {source} is stale (maximum {max_age_hours:.2}h)"
        )),
        None => Err(format!(
            "selected artifact {source} has unavailable or invalid modification time"
        )),
    }
}

fn pijs_workload_candidate_paths(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for dir in perf_evidence_dirs(root) {
        paths.extend(pijs_workload_candidate_paths_in_evidence_dir(&dir));
    }
    for dir in target_dir_candidates(root) {
        paths.extend(pijs_workload_candidate_paths_in_target_dir(&dir));
    }
    dedup_paths(paths)
}

fn pijs_workload_candidate_paths_in_target_dir(target_dir: &Path) -> Vec<PathBuf> {
    let perf_dir = target_dir.join("perf");
    [
        "perf/pijs_workload_perf.jsonl",
        "release/pijs_workload_release.jsonl",
        "debug/pijs_workload_debug.jsonl",
        "pijs_workload.jsonl",
        "results/pijs_workload.jsonl",
    ]
    .into_iter()
    .map(|relative| perf_dir.join(relative))
    .collect()
}

fn pijs_workload_candidate_paths_in_evidence_dir(evidence_dir: &Path) -> Vec<PathBuf> {
    dedup_paths(
        [
            "pijs_workload_perf.jsonl",
            "pijs_workload_release.jsonl",
            "pijs_workload_debug.jsonl",
            "pijs_workload.jsonl",
            "results/pijs_workload.jsonl",
            "perf/pijs_workload_perf.jsonl",
            "perf/pijs_workload_release.jsonl",
            "perf/pijs_workload_debug.jsonl",
            "perf/pijs_workload.jsonl",
            "perf/results/pijs_workload.jsonl",
        ]
        .into_iter()
        .map(|relative| evidence_dir.join(relative))
        .collect(),
    )
}

fn read_criterion_load_time(root: &Path, ext: &str) -> (Option<f64>, String) {
    let verified = match verify_cold_load_control_for_root(root, ext) {
        Ok(verified) => verified,
        Err(error) => return (None, error.to_string()),
    };
    let Some(estimates) = read_json_file(&verified.artifact_path) else {
        return (
            None,
            "verified Criterion estimate became unreadable".to_string(),
        );
    };
    let Some(mean_ns) = estimates
        .get("mean")
        .and_then(|mean| mean.get("point_estimate"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
    else {
        return (
            None,
            "verified Criterion estimate has no finite non-negative mean.point_estimate"
                .to_string(),
        );
    };
    let source = format!(
        "{}#control=bench_env_v1;control_sha256={};artifact_sha256={};bench_env_sha256={};noise_score={};governor={};aslr={};thp={}",
        display_source_path(root, &verified.artifact_path),
        verified.control_sha256,
        verified.artifact_sha256,
        verified.bench_env_sha256,
        verified.noise_score,
        verified.governor,
        verified.aslr,
        verified.thp,
    );
    (Some(mean_ns / 1_000_000.0), source)
}

fn read_total_load_time(root: &Path) -> (Option<f64>, String) {
    let path = root.join("tests/ext_conformance/reports/load_time_benchmark.json");
    if let Some(report) = read_json_file(&path)
        && let Some(results) = report.get("results").and_then(Value::as_array)
    {
        let total_ms: f64 = results
            .iter()
            .filter_map(|r| {
                r.get("rust")
                    .and_then(|rust| rust.get("load_time_ms"))
                    .and_then(Value::as_f64)
            })
            .sum();
        return (
            Some(total_ms),
            "load_time_benchmark.json (sum of Rust load times)".to_string(),
        );
    }
    (None, "no load time benchmark data".to_string())
}

fn read_stress_rss_growth(root: &Path) -> (Option<f64>, String) {
    let mut candidate_paths = evidence_then_target_paths(
        root,
        &[
            "stress_triage.json",
            "results/stress_triage.json",
            "perf/stress_triage.json",
            "perf/results/stress_triage.json",
        ],
        &["perf/stress_triage.json", "perf/results/stress_triage.json"],
    );
    if !post_generation_mode_is_active() {
        candidate_paths.push(root.join("tests/perf/reports/stress_triage.json"));
    }
    let candidate_paths = dedup_paths(candidate_paths);

    for path in candidate_paths {
        if let Some(triage) = read_json_file(&path) {
            let pct = triage
                .get("rss_growth_pct")
                .and_then(Value::as_f64)
                .or_else(|| {
                    triage
                        .get("results")
                        .and_then(|results| results.get("rss"))
                        .and_then(|rss| rss.get("growth_pct"))
                        .and_then(Value::as_f64)
                });

            if let Some(value) = pct {
                let normalized_percent = if value <= 1.0 { value * 100.0 } else { value };
                return (Some(normalized_percent), display_source_path(root, &path));
            }
        }
    }
    (None, "no stress test data".to_string())
}

// ─── New Data Readers (bd-20s9) ──────────────────────────────────────────────

fn read_criterion_startup(root: &Path, subcommand: &str) -> (Option<f64>, String) {
    // Criterion stores startup benchmarks at target/criterion/startup/<subcommand>/warm/new/estimates.json
    let relative = format!("criterion/startup/{subcommand}/warm/new/estimates.json");
    for path in criterion_estimate_candidate_paths(root, &relative) {
        if let Some(estimates) = read_json_file(&path)
            && let Some(mean_ns) = estimates
                .get("mean")
                .and_then(|m| m.get("point_estimate"))
                .and_then(Value::as_f64)
        {
            let ms = mean_ns / 1_000_000.0;
            return (Some(ms), display_source_path(root, &path));
        }
    }
    (None, format!("no criterion data for startup/{subcommand}"))
}

fn criterion_sample_p95_ns(sample: &Value) -> Option<f64> {
    let iterations = sample.get("iters")?.as_array()?;
    let times = sample.get("times")?.as_array()?;
    if iterations.is_empty() || iterations.len() != times.len() {
        return None;
    }
    let mut per_iteration_ns = Vec::with_capacity(iterations.len());
    for (iterations, elapsed_ns) in iterations.iter().zip(times) {
        let iterations = iterations
            .as_f64()
            .filter(|value| value.is_finite() && *value > 0.0)?;
        let elapsed_ns = elapsed_ns
            .as_f64()
            .filter(|value| value.is_finite() && *value > 0.0)?;
        let value = elapsed_ns / iterations;
        if !value.is_finite() || value <= 0.0 {
            return None;
        }
        per_iteration_ns.push(value);
    }
    per_iteration_ns.sort_by(f64::total_cmp);
    let rank = (per_iteration_ns.len() * 95).div_ceil(100);
    per_iteration_ns.get(rank.saturating_sub(1)).copied()
}

fn read_criterion_context_intelligence(root: &Path, bench_name: &str) -> (Option<f64>, String) {
    let max_age_hours = max_artifact_age_hours();
    let mut rejected = Vec::new();
    for path in context_criterion_sample_candidate_paths(root, bench_name) {
        let Some(age_hours) = artifact_age_hours(&path) else {
            rejected.push(format!(
                "{} (missing or timestamp unavailable)",
                display_source_path(root, &path)
            ));
            continue;
        };
        if age_hours > max_age_hours {
            rejected.push(format!(
                "{} (stale: {age_hours:.2}h)",
                display_source_path(root, &path)
            ));
            continue;
        }
        let Some(sample) = read_json_file(&path) else {
            rejected.push(format!(
                "{} (invalid JSON)",
                display_source_path(root, &path)
            ));
            continue;
        };
        let Some(p95_ns) = criterion_sample_p95_ns(&sample) else {
            rejected.push(format!(
                "{} (invalid positive iters/times sample)",
                display_source_path(root, &path)
            ));
            continue;
        };
        return (Some(p95_ns / 1_000_000.0), display_source_path(root, &path));
    }
    (
        None,
        format!(
            "no fresh valid Criterion p95 sample for semantic_context/{bench_name}/{CONTEXT_BENCH_CASE}: {}",
            rejected.join(", ")
        ),
    )
}

fn read_context_intelligence_budget_metric(
    root: &Path,
    budget_name: &str,
    criterion_bench_name: Option<&str>,
) -> (Option<f64>, String) {
    if let Some(bench_name) = criterion_bench_name {
        return read_criterion_context_intelligence(root, bench_name);
    }
    let Some(metric_key) = context_intelligence_budget_metric_key(budget_name) else {
        return (
            None,
            format!("no context intelligence metric key for {budget_name}"),
        );
    };
    match load_context_intelligence_budget_payload(root, max_artifact_age_hours()) {
        Ok((path, payload)) => context_intelligence_metric_value(&payload, metric_key).map_or_else(
            || {
                (
                    None,
                    format!("no context intelligence budget artifact metric {metric_key}"),
                )
            },
            |value| (Some(value), display_source_path(root, &path)),
        ),
        Err(_) => (
            None,
            format!("no context intelligence budget artifact metric {metric_key}"),
        ),
    }
}

fn read_scenario_runner_per_call(root: &Path, scenario: &str) -> (Option<f64>, String) {
    let candidates = evidence_then_target_paths(
        root,
        &[
            "scenario_runner.jsonl",
            "results/scenario_runner.jsonl",
            "perf/scenario_runner.jsonl",
            "perf/results/scenario_runner.jsonl",
        ],
        &[
            "perf/scenario_runner.jsonl",
            "perf/results/scenario_runner.jsonl",
        ],
    );
    // Find the worst (max) per_call_us across all extensions for this scenario.
    let mut max_us: Option<f64> = None;
    let mut source: Option<String> = None;
    for path in candidates {
        for event in read_jsonl_file(&path) {
            if event.get("scenario").and_then(Value::as_str) != Some(scenario) {
                continue;
            }
            if let Some(us) = event.get("per_call_us").and_then(Value::as_f64) {
                max_us = Some(max_us.map_or(us, |prev: f64| prev.max(us)));
                source.get_or_insert_with(|| display_source_path(root, &path));
            }
        }
    }
    let source = source.unwrap_or_else(|| format!("no scenario_runner data for {scenario}"));
    if let Some(us) = max_us {
        (Some(us), source)
    } else {
        (None, source)
    }
}

fn read_criterion_policy_eval(root: &Path) -> (Option<f64>, String) {
    // Policy eval benchmarks: target/criterion/ext_policy/evaluate/*/new/estimates.json
    // Take the worst (max) across all policy variants, convert ns → ns.
    let mut max_ns: Option<f64> = None;
    for path in collect_estimate_json_files_from_bases(&criterion_base_candidates(
        root,
        "criterion/ext_policy/evaluate",
    )) {
        if let Some(estimates) = read_json_file(&path)
            && let Some(mean_ns) = estimates
                .get("mean")
                .and_then(|m| m.get("point_estimate"))
                .and_then(Value::as_f64)
        {
            max_ns = Some(max_ns.map_or(mean_ns, |prev: f64| prev.max(mean_ns)));
        }
    }
    max_ns.map_or_else(
        || (None, "no criterion data for policy eval".to_string()),
        |ns| (Some(ns), "criterion: ext_policy/evaluate (max)".to_string()),
    )
}

fn read_idle_memory_rss(root: &Path) -> (Option<f64>, String) {
    let verified = match verify_idle_rss_control_for_root(root) {
        Ok(verified) => verified,
        Err(error) => return (None, error.to_string()),
    };
    let source = format!(
        "{}#control=idle_rss_v1;control_sha256={};pid={};process={};allocator={};binary_sha256={};rss_bytes={};sample_count={};rss_spread_bytes={};settle_ms={};bench_env_sha256={};governor={};noise_score={}",
        display_source_path(root, &verified.control_path),
        verified.control_sha256,
        verified.pid,
        verified.process_name,
        verified.allocator,
        verified.binary_sha256,
        verified.rss_bytes,
        verified.sample_count,
        verified.rss_spread_bytes,
        verified.settle_ms,
        verified.bench_env_sha256,
        verified.governor,
        verified.noise_score,
    );
    (Some(verified.rss_bytes as f64 / 1024.0 / 1024.0), source)
}

fn read_binary_size(root: &Path) -> (Option<f64>, String) {
    let verified = match verify_binary_size_control_for_root(root) {
        Ok(verified) => verified,
        Err(error) => return (None, error.to_string()),
    };
    let source = format!(
        "{}#control=release_binary_v1;control_sha256={};binary_sha256={};size_bytes={};profile=release;opt_level=3;strip=true",
        display_source_path(root, &verified.control_path),
        verified.control_sha256,
        verified.binary_sha256,
        verified.size_bytes,
    );
    (Some(verified.size_bytes as f64 / 1024.0 / 1024.0), source)
}

fn read_criterion_protocol_parse(root: &Path) -> (Option<f64>, String) {
    // Protocol parse: target/criterion/ext_protocol/parse_and_validate/*/new/estimates.json
    // Take the worst (max) across variants, convert ns → us.
    let mut max_us: Option<f64> = None;
    for path in collect_estimate_json_files_from_bases(&criterion_base_candidates(
        root,
        "criterion/ext_protocol/parse_and_validate",
    )) {
        if let Some(estimates) = read_json_file(&path)
            && let Some(mean_ns) = estimates
                .get("mean")
                .and_then(|m| m.get("point_estimate"))
                .and_then(Value::as_f64)
        {
            let us = mean_ns / 1000.0;
            max_us = Some(max_us.map_or(us, |prev: f64| prev.max(us)));
        }
    }
    max_us.map_or_else(
        || (None, "no criterion data for protocol parse".to_string()),
        |us| {
            (
                Some(us),
                "criterion: ext_protocol/parse_and_validate (max)".to_string(),
            )
        },
    )
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[test]
fn target_dir_resolution_honors_cargo_target_dir_shape() {
    let root = Path::new("/workspace/pi_agent_rust");

    assert_eq!(resolve_target_dir(root, None), root.join("target"));
    assert_eq!(
        resolve_target_dir(root, Some(std::ffi::OsStr::new("target/sunnybeacon"))),
        root.join("target/sunnybeacon")
    );
    assert_eq!(
        resolve_target_dir(
            root,
            Some(std::ffi::OsStr::new(
                "/data/tmp/pi_agent_rust_cargo/sunnybeacon/target"
            ))
        ),
        PathBuf::from("/data/tmp/pi_agent_rust_cargo/sunnybeacon/target")
    );
}

#[test]
fn explicit_target_dir_is_authoritative_and_fixture_roots_are_hermetic() {
    let project = Path::new("/workspace/pi_agent_rust");
    let explicit = std::ffi::OsStr::new("/data/tmp/pi-release-target");
    assert_eq!(
        target_dir_candidates_for(project, project, Some(explicit)),
        vec![PathBuf::from("/data/tmp/pi-release-target")],
        "an explicit Cargo target must not fall through to ignored repo-local artifacts"
    );

    let fixture = Path::new("/tmp/pi-budget-fixture");
    assert_eq!(
        target_dir_candidates_for(fixture, project, Some(explicit)),
        vec![fixture.join("target")],
        "fixture evaluations must not inherit the real project's target directory"
    );
}

#[test]
fn pijs_workload_candidates_follow_resolved_target_dir() {
    let root = Path::new("/workspace/pi_agent_rust");
    let candidates = pijs_workload_candidate_paths_in_target_dir(&resolve_target_dir(root, None));

    assert_eq!(
        candidates[0],
        root.join("target/perf/perf/pijs_workload_perf.jsonl")
    );
    assert_eq!(candidates[3], root.join("target/perf/pijs_workload.jsonl"));
    assert_eq!(
        candidates[4],
        root.join("target/perf/results/pijs_workload.jsonl")
    );
}

#[test]
fn pijs_workload_candidates_accept_staged_evidence_dir_layout() {
    let evidence_dir = Path::new("/workspace/pi_agent_rust/tests/perf/reports/staged");
    let candidates = pijs_workload_candidate_paths_in_evidence_dir(evidence_dir);

    assert_eq!(candidates[0], evidence_dir.join("pijs_workload_perf.jsonl"));
    assert_eq!(candidates[3], evidence_dir.join("pijs_workload.jsonl"));
    assert_eq!(
        candidates[9],
        evidence_dir.join("perf/results/pijs_workload.jsonl")
    );
}

#[test]
fn context_intelligence_budget_artifacts_follow_resolved_target_dir() {
    let root = Path::new("/workspace/pi_agent_rust");
    let candidates = budget_artifact_candidates(root, "context_graph_build_cold_p95");
    let machine_candidates = context_intelligence_budget_candidate_paths(root);

    assert!(
        candidates.contains(&root.join(
            "target/criterion/semantic_context/graph_build_cold/large_workspace/new/sample.json"
        )),
        "context graph build budget must inspect the resolved cargo target dir: {candidates:?}"
    );
    assert!(
        machine_candidates
            .contains(&root.join("target/perf/context_intelligence_planner_budget.json")),
        "context intelligence budget artifact must inspect the resolved cargo target dir: {machine_candidates:?}"
    );
    assert!(
        context_intelligence_budget_candidate_paths_in_evidence_dir(Path::new(
            "/workspace/pi_agent_rust/docs/evidence/perf"
        ))
        .contains(&PathBuf::from(
            "/workspace/pi_agent_rust/docs/evidence/perf/perf/results/context_intelligence_planner_budget.json"
        )),
        "staged perf evidence dirs must support nested perf/results artifacts"
    );
}

#[test]
fn budget_definitions_are_valid() {
    for budget in BUDGETS {
        assert!(!budget.name.is_empty(), "budget name must not be empty");
        assert!(
            !budget.category.is_empty(),
            "budget category must not be empty"
        );
        assert!(budget.threshold > 0.0, "budget threshold must be positive");
        assert!(!budget.unit.is_empty(), "budget unit must not be empty");
        assert!(
            !budget.methodology.is_empty(),
            "budget methodology must not be empty"
        );
    }
    eprintln!("[budgets] {} budgets defined", BUDGETS.len());
}

#[test]
fn budget_names_are_unique() {
    let mut seen = std::collections::HashSet::new();
    for budget in BUDGETS {
        assert!(
            seen.insert(budget.name),
            "duplicate budget name: {}",
            budget.name
        );
    }
}

#[test]
fn budget_comparison_directions_are_explicit_and_not_name_derived() {
    let minimum_budgets = BUDGETS
        .iter()
        .filter(|budget| budget.comparison == BudgetComparison::Minimum)
        .map(|budget| budget.name)
        .collect::<Vec<_>>();
    assert_eq!(minimum_budgets, vec!["tool_call_throughput_min"]);

    let maximum = BUDGETS
        .iter()
        .find(|budget| budget.name == "tool_call_latency_mean")
        .expect("maximum budget");
    assert_eq!(
        classify_budget_status(maximum, Some(maximum.threshold), true),
        "PASS"
    );
    assert_eq!(
        classify_budget_status(maximum, Some(maximum.threshold + 1.0), true),
        "FAIL"
    );

    let minimum = BUDGETS
        .iter()
        .find(|budget| budget.name == "tool_call_throughput_min")
        .expect("minimum budget");
    assert_eq!(
        classify_budget_status(minimum, Some(minimum.threshold), true),
        "PASS"
    );
    assert_eq!(
        classify_budget_status(minimum, Some(minimum.threshold - 1.0), true),
        "FAIL"
    );
}

#[test]
fn budget_inventory_has_stable_cross_language_serialization() {
    let canonical = budget_inventory_canonical_json();
    let parsed: Value = serde_json::from_str(&canonical).expect("canonical inventory is JSON");
    assert_eq!(
        parsed.as_array().map(Vec::len),
        Some(BUDGETS.len()),
        "canonical inventory must serialize every budget in declaration order"
    );
    assert!(canonical.starts_with(
        "[{\"name\":\"startup_version_p95\",\"category\":\"startup\",\"metric\":\"p95 latency\",\"unit\":\"ms\",\"threshold\":100.000000,\"comparison\":\"maximum\",\"ci_enforced\":true,\"methodology\":"
    ));
    assert!(canonical.contains(
        "\"name\":\"tool_call_throughput_min\",\"category\":\"tool_call\",\"metric\":\"minimum calls/sec\",\"unit\":\"calls/sec\",\"threshold\":5000.000000,\"comparison\":\"minimum\""
    ));
    assert_eq!(
        budget_inventory_sha256(),
        "85ea5705c7472c3e7b85b6e31552ee57f245406e5b8c636b6555f3bbda7f6cc6",
        "canonical budget inventory drifted"
    );
}

#[test]
fn ci_enforced_budgets_have_data_sources() {
    // CI-enforced budgets should have measurement data available
    let ci_budgets: Vec<_> = BUDGETS.iter().filter(|b| b.ci_enforced).collect();
    eprintln!(
        "[budgets] {} CI-enforced budgets out of {} total",
        ci_budgets.len(),
        BUDGETS.len()
    );
    for budget in &ci_budgets {
        eprintln!(
            "  {} ({}): {} {} {}",
            budget.name, budget.category, budget.threshold, budget.unit, budget.methodology
        );
    }
    assert!(
        ci_budgets.len() >= 5,
        "should have at least 5 CI-enforced budgets"
    );
}

#[test]
fn ci_enforced_budgets_fail_on_regression_or_missing_data() {
    let strict = perf_strict_mode();
    let root = project_root();
    let post_generation_policy = if post_generation_mode_is_active() {
        let policy = post_generation_evidence_policy(&root).unwrap_or_else(|detail| {
            panic!("invalid_post_generation_evidence_configuration: {detail}")
        });
        let policy = policy.unwrap_or_else(|| {
            panic!(
                "invalid_post_generation_evidence_configuration: post-generation mode resolved to discovery mode"
            )
        });
        validate_post_generation_evidence_inventory(&policy).unwrap_or_else(|detail| {
            panic!("invalid_post_generation_evidence_inventory: {detail}")
        });
        Some(policy)
    } else {
        None
    };

    let mut checked_with_data = 0usize;
    let mut checked_without_data = 0usize;
    let mut regressions = Vec::new();
    let mut no_data_budgets = Vec::new();
    let mut missing_data_failures = Vec::new();

    for budget in BUDGETS.iter().filter(|budget| budget.ci_enforced) {
        let result = check_budget(budget);
        match result.status.as_str() {
            "PASS" => {
                if result.actual.is_some() {
                    checked_with_data += 1;
                }
            }
            "FAIL" => {
                if let Some(actual) = result.actual {
                    checked_with_data += 1;
                    regressions.push(format!(
                        "{}: actual={actual:.3}{} threshold={:.3}{} source={}",
                        budget.name, budget.unit, budget.threshold, budget.unit, result.source
                    ));
                } else {
                    checked_without_data += 1;
                    missing_data_failures.push(format!(
                        "{}: FAIL (missing measurement data; source={})",
                        budget.name, result.source
                    ));
                }
            }
            _ => {
                checked_without_data += 1;
                no_data_budgets.push(format!(
                    "{}: NO_DATA (source={})",
                    budget.name, result.source
                ));
            }
        }
    }

    let data_contract_failures = collect_data_contract_failures(&root);

    eprintln!(
        "[budget] CI-enforced: with_data={checked_with_data}, without_data={checked_without_data}, strict={strict}"
    );
    if !no_data_budgets.is_empty() {
        eprintln!(
            "[budget] CI-enforced budgets with NO_DATA:\n  {}",
            no_data_budgets.join("\n  ")
        );
    }
    if !missing_data_failures.is_empty() {
        eprintln!(
            "[budget] CI-enforced budgets failing due to missing data:\n  {}",
            missing_data_failures.join("\n  ")
        );
    }
    if !data_contract_failures.is_empty() {
        let formatted = data_contract_failures
            .iter()
            .map(|failure| {
                let budget_name = failure
                    .budget_name
                    .as_deref()
                    .map_or_else(|| "<global>".to_string(), ToString::to_string);
                format!(
                    "{} [{}]: {}",
                    failure.contract_id, budget_name, failure.detail
                )
            })
            .collect::<Vec<_>>()
            .join("\n  ");
        eprintln!("[budget] Data contract failures:\n  {formatted}");
    }

    assert!(
        regressions.is_empty(),
        "CI budget regressions detected:\n{}",
        regressions.join("\n")
    );

    if strict {
        assert!(
            missing_data_failures.is_empty(),
            "CI-enforced budgets missing measurement data must fail closed:\n{}",
            missing_data_failures.join("\n")
        );
        assert!(
            data_contract_failures.is_empty(),
            "CI-enforced data-contract violations detected:\n{}",
            data_contract_failures
                .iter()
                .map(|failure| format!(
                    "{} [{}]: {}",
                    failure.contract_id,
                    failure.budget_name.as_deref().unwrap_or("<global>"),
                    failure.detail
                ))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    if let Some(policy) = post_generation_policy.as_ref() {
        validate_post_generation_evidence_inventory(policy).unwrap_or_else(|detail| {
            panic!("post_generation_evidence_changed_during_consumption: {detail}")
        });
    }
}

#[test]
fn check_tool_call_mean_latency_budget() {
    let budget = BUDGETS
        .iter()
        .find(|b| b.name == "tool_call_latency_mean")
        .expect("tool_call_latency_mean budget should exist");

    let result = check_budget(budget);
    eprintln!(
        "[budget] {}: actual={:?} {} (threshold={} {}), status={}",
        result.budget_name,
        result.actual,
        result.unit,
        result.threshold,
        result.unit,
        result.status
    );

    if let Some(actual) = result.actual {
        assert!(
            actual <= budget.threshold,
            "mean tool call latency {actual}us exceeds budget {}us",
            budget.threshold
        );
    }
}

#[test]
fn check_tool_call_throughput_budget() {
    let budget = BUDGETS
        .iter()
        .find(|b| b.name == "tool_call_throughput_min")
        .expect("tool_call_throughput_min budget should exist");

    let result = check_budget(budget);
    eprintln!(
        "[budget] {}: actual={:?} {} (threshold={} {}), status={}",
        result.budget_name,
        result.actual,
        result.unit,
        result.threshold,
        result.unit,
        result.status
    );

    if let Some(actual) = result.actual {
        assert!(
            actual >= budget.threshold,
            "tool call throughput {actual} calls/sec below budget {} calls/sec",
            budget.threshold
        );
    }
}

#[test]
fn pijs_workload_profile_field_is_present_when_data_exists() {
    let root = project_root();
    let (events, source) = match load_pijs_workload_artifact(&root) {
        PijsWorkloadArtifact::Missing => {
            eprintln!("[budget] No pijs_workload data — skipping profile field check");
            return;
        }
        PijsWorkloadArtifact::Invalid { source, detail } => {
            panic!("invalid pijs_workload artifact {source}: {detail}");
        }
        PijsWorkloadArtifact::Loaded { events, source, .. } => (events, source),
    };

    for event in &events {
        let profile = event
            .get("build_profile")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            !profile.trim().is_empty(),
            "pijs_workload event missing non-empty build_profile in {source}: {event}"
        );
        assert!(
            event
                .get("build_profile_verified")
                .and_then(Value::as_bool)
                .is_some(),
            "pijs_workload event missing boolean build_profile_verified in {source}: {event}"
        );
    }
}

fn valid_pijs_gate_record(root: &Path, tool_calls_per_iteration: u64) -> Value {
    let iterations = PIJS_REGRESSION_GATE_ITERATIONS;
    let total_calls = iterations * tool_calls_per_iteration;
    let elapsed_us = total_calls * 99 / 2;
    let elapsed_us_f64 = elapsed_us as f64;
    let binary_path = root.join("target/perf/examples/pijs_workload");
    std::fs::create_dir_all(binary_path.parent().expect("PiJS binary parent"))
        .expect("create PiJS binary parent");
    if !binary_path.exists() {
        std::fs::write(&binary_path, b"canonical-pijs-test-binary")
            .expect("write PiJS test binary");
    }
    let binary_path = std::fs::canonicalize(binary_path).expect("canonicalize PiJS test binary");
    let binary_sha256 = sha256_file(&binary_path).expect("hash PiJS test binary");
    let binary_path = binary_path.display().to_string();
    let source_commit = "0123456789abcdef0123456789abcdef01234567";
    let config_hash = benchmark_provenance_config_hash(&BenchmarkProvenance {
        source_commit,
        source_dirty: false,
        build_profile: "perf",
        executable_build_profile: "perf",
        verification: BenchmarkBuildVerification {
            executable_profile: true,
            build_fingerprint: true,
            build_profile: true,
        },
        build_fingerprint_contract: BUILD_FINGERPRINT_CONTRACT,
        compiled_profile_family: "release",
        compiled_opt_level: "3",
        compiled_debug: "true",
        compiled_features: CANONICAL_PIJS_PERF_FEATURES,
        binary_path: &binary_path,
        binary_sha256: &binary_sha256,
        debug_assertions: false,
    });
    let mut record = json!({
        "schema": "pi.perf.workload.v1",
        "timestamp": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "run_id": "pijs-test-run",
        "correlation_id": "pijs-test-run",
        "source_commit": source_commit,
        "source_dirty": false,
        "tool": "pijs_workload",
        "scenario": "tool_call_roundtrip",
        "iterations": iterations,
        "tool_calls_per_iteration": tool_calls_per_iteration,
        "total_calls": total_calls,
        "elapsed_ms": elapsed_us / 1_000,
        "elapsed_us": elapsed_us,
        "elapsed_us_f64": elapsed_us_f64,
        "per_call_us": elapsed_us / total_calls,
        "per_call_us_f64": 49.5,
        "calls_per_sec": total_calls * 1_000_000 / elapsed_us,
    });
    let provenance = json!({
        "build_profile": "perf",
        "build_profile_verified": true,
        "build_fingerprint_contract": BUILD_FINGERPRINT_CONTRACT,
        "build_fingerprint_verified": true,
        "compiled_profile_family": "release",
        "compiled_opt_level": "3",
        "compiled_debug": "true",
        "compiled_features": CANONICAL_PIJS_PERF_FEATURES,
        "executable_build_profile": "perf",
        "executable_profile_verified": true,
        "debug_assertions": false,
        "binary_path": binary_path,
        "binary_sha256": binary_sha256,
        "config_hash": config_hash,
        "runtime_engine": "quickjs",
        "evidence_class": "measured",
        "confidence": "high",
        "eligible_for_regression_gate": true,
        "measurement_method": "wall_clock_observation",
        "measurement_boundary": "production_extension_manager",
        "measurement_contract_version": "production_extension_manager.v1",
        "disk_cache_policy": "disabled",
        "host_page_cache_policy": "not_applicable_measured_region",
        "allocator_requested": "system",
        "allocator_request_source": "env",
        "allocator_effective": "system",
        "allocator_fallback_reason": null
    });
    record.as_object_mut().expect("PiJS fixture record").extend(
        provenance
            .as_object()
            .expect("PiJS fixture provenance")
            .clone(),
    );
    record
}

fn write_pijs_workload_records(path: &Path, records: &[Value]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create pijs workload artifact directory");
    }
    let payload = records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(path, format!("{payload}\n")).expect("write pijs workload artifact");
}

fn retarget_pijs_record(record: &mut Value, binary_path: &Path, contents: &[u8]) {
    std::fs::create_dir_all(binary_path.parent().expect("PiJS binary parent"))
        .expect("create PiJS binary parent");
    std::fs::write(binary_path, contents).expect("write retargeted PiJS binary");
    let binary_path = std::fs::canonicalize(binary_path).expect("canonicalize PiJS binary");
    record["binary_path"] = json!(binary_path.display().to_string());
    record["executable_build_profile"] =
        json!(profile_from_target_path(&binary_path).expect("derive retargeted binary profile"));
    record["binary_sha256"] =
        json!(sha256_file(&binary_path).expect("hash retargeted PiJS binary"));
    refresh_pijs_test_config_hash(record);
}

fn refresh_pijs_test_config_hash(record: &mut Value) {
    let features = record["compiled_features"]
        .as_array()
        .expect("compiled features")
        .iter()
        .map(|value| value.as_str().expect("compiled feature string"))
        .collect::<Vec<_>>();
    let hash = benchmark_provenance_config_hash(&BenchmarkProvenance {
        source_commit: record["source_commit"].as_str().expect("source commit"),
        source_dirty: record["source_dirty"].as_bool().expect("source dirty"),
        build_profile: record["build_profile"].as_str().expect("build profile"),
        executable_build_profile: record["executable_build_profile"]
            .as_str()
            .expect("executable build profile"),
        verification: BenchmarkBuildVerification {
            executable_profile: record["executable_profile_verified"]
                .as_bool()
                .expect("executable profile verified"),
            build_fingerprint: record["build_fingerprint_verified"]
                .as_bool()
                .expect("build fingerprint verified"),
            build_profile: record["build_profile_verified"]
                .as_bool()
                .expect("build profile verified"),
        },
        build_fingerprint_contract: record["build_fingerprint_contract"]
            .as_str()
            .expect("build fingerprint contract"),
        compiled_profile_family: record["compiled_profile_family"]
            .as_str()
            .expect("compiled profile family"),
        compiled_opt_level: record["compiled_opt_level"]
            .as_str()
            .expect("compiled opt level"),
        compiled_debug: record["compiled_debug"].as_str().expect("compiled debug"),
        compiled_features: &features,
        binary_path: record["binary_path"].as_str().expect("binary path"),
        binary_sha256: record["binary_sha256"].as_str().expect("binary sha256"),
        debug_assertions: record["debug_assertions"]
            .as_bool()
            .expect("debug assertions"),
    });
    record["config_hash"] = json!(hash);
}

#[test]
fn pijs_workload_reader_prefers_profile_labeled_artifact_path() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let profile_dir = tmp.path().join("target/perf/perf");
    std::fs::create_dir_all(&profile_dir).expect("create profile perf dir");
    let path = profile_dir.join("pijs_workload_perf.jsonl");
    write_pijs_workload_records(
        &path,
        &[
            valid_pijs_gate_record(tmp.path(), 1),
            valid_pijs_gate_record(tmp.path(), 10),
        ],
    );

    let (latency, source) = read_pijs_workload_mean_latency(tmp.path());
    assert_eq!(latency, Some(49.5));
    assert_eq!(
        source,
        "cargo-target[0]://perf/perf/pijs_workload_perf.jsonl"
    );
}

#[test]
fn pijs_gate_reader_accepts_perf_quickjs_production_record() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    write_pijs_workload_records(
        &path,
        &[
            valid_pijs_gate_record(tmp.path(), 1),
            valid_pijs_gate_record(tmp.path(), 10),
        ],
    );

    assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, Some(49.5));
    let throughput = read_pijs_workload_throughput(tmp.path())
        .0
        .expect("canonical throughput");
    assert!((throughput - (1_000_000.0 / 49.5)).abs() < 1e-9);
    assert!(
        evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS).is_empty()
    );
}

#[test]
fn pijs_gate_reader_accepts_custom_cargo_target_dir_layout() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let artifact = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let binary = tmp.path().join("pi-build/perf/examples/pijs_workload");
    let mut latency = valid_pijs_gate_record(tmp.path(), 1);
    let mut throughput = valid_pijs_gate_record(tmp.path(), 10);
    retarget_pijs_record(&mut latency, &binary, b"custom-target-pijs-binary");
    retarget_pijs_record(&mut throughput, &binary, b"custom-target-pijs-binary");
    write_pijs_workload_records(&artifact, &[latency, throughput]);

    assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, Some(49.5));
}

#[test]
fn pijs_gate_reader_accepts_hash_bound_cargo_bench_executable() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let artifact = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let binary = tmp
        .path()
        .join("pi-build/perf/deps/pijs_workload-0123456789abcdef");
    let mut latency = valid_pijs_gate_record(tmp.path(), 1);
    let mut throughput = valid_pijs_gate_record(tmp.path(), 10);
    retarget_pijs_record(&mut latency, &binary, b"cargo-bench-pijs-binary");
    retarget_pijs_record(&mut throughput, &binary, b"cargo-bench-pijs-binary");
    write_pijs_workload_records(&artifact, &[latency, throughput]);

    assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, Some(49.5));
}

#[test]
fn pijs_gate_reader_rejects_forged_metrics() {
    let cases = [
        (
            1_u64,
            "per_call_us_f64",
            json!(0.01),
            "per_call_us_f64 is inconsistent",
        ),
        (
            10_u64,
            "calls_per_sec",
            json!(9_999_999),
            "calls_per_sec must equal",
        ),
    ];
    for (lane, field, forged_value, expected_error) in cases {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
        let mut latency = valid_pijs_gate_record(tmp.path(), 1);
        let mut throughput = valid_pijs_gate_record(tmp.path(), 10);
        if lane == 1 {
            latency[field] = forged_value;
        } else {
            throughput[field] = forged_value;
        }
        write_pijs_workload_records(&path, &[latency, throughput]);

        let failures =
            evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
        assert_eq!(failures.len(), 2);
        assert!(
            failures
                .iter()
                .all(|failure| failure.detail.contains(expected_error))
        );
    }
}

#[test]
fn pijs_gate_reader_rejects_stale_timestamp_even_when_artifact_mtime_is_fresh() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let stale = (chrono::Utc::now() - chrono::TimeDelta::hours(48)).to_rfc3339();
    let mut latency = valid_pijs_gate_record(tmp.path(), 1);
    let mut throughput = valid_pijs_gate_record(tmp.path(), 10);
    latency["timestamp"] = json!(stale);
    throughput["timestamp"] = latency["timestamp"].clone();
    write_pijs_workload_records(&path, &[latency, throughput]);

    let failures = evaluate_pijs_workload_gate_contract(tmp.path(), 24.0);
    assert_eq!(failures.len(), 2);
    assert!(
        failures
            .iter()
            .all(|failure| failure.detail.contains("is stale"))
    );
}

#[test]
fn pijs_gate_reader_rejects_mixed_run_identity_and_duplicate_lanes() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let latency = valid_pijs_gate_record(tmp.path(), 1);
    let mut throughput = valid_pijs_gate_record(tmp.path(), 10);
    throughput["run_id"] = json!("other-run");
    throughput["correlation_id"] = json!("other-run");
    write_pijs_workload_records(&path, &[latency.clone(), throughput]);
    assert!(
        read_pijs_workload_mean_latency(tmp.path())
            .1
            .contains("must share run_id")
    );

    write_pijs_workload_records(
        &path,
        &[
            latency.clone(),
            latency,
            valid_pijs_gate_record(tmp.path(), 10),
        ],
    );
    assert!(
        read_pijs_workload_mean_latency(tmp.path())
            .1
            .contains("exactly two eligible records")
    );
}

#[test]
fn pijs_gate_reader_rejects_binary_hash_allocator_and_feature_conflicts() {
    for (field, value, expected_error) in [
        (
            "binary_sha256",
            json!("0".repeat(64)),
            "binary_sha256 does not match",
        ),
        (
            "allocator_effective",
            json!("jemalloc"),
            "allocator_effective must equal \"system\"",
        ),
        (
            "compiled_features",
            json!(["sqlite-sessions"]),
            "compiled_features must equal canonical shipping feature set",
        ),
        (
            "compiled_opt_level",
            json!("z"),
            "compiled_opt_level must equal \"3\"",
        ),
        ("source_dirty", json!(true), "source_dirty must equal false"),
    ] {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
        let mut latency = valid_pijs_gate_record(tmp.path(), 1);
        latency[field] = value;
        write_pijs_workload_records(&path, &[latency, valid_pijs_gate_record(tmp.path(), 10)]);
        let failures =
            evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
        assert!(
            failures
                .iter()
                .all(|failure| failure.detail.contains(expected_error)),
            "unexpected failures: {failures:?}"
        );
    }
}

#[test]
fn pijs_gate_reader_rejects_zero_work() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let mut record = valid_pijs_gate_record(tmp.path(), 1);
    record["iterations"] = json!(0);
    record["total_calls"] = json!(0);
    write_pijs_workload_records(&path, &[record]);

    assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, None);
    let failures = evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
    assert!(failures.iter().any(|failure| {
        failure.contract_id == "ineligible_pijs_workload_artifact"
            && failure.budget_name.as_deref() == Some("tool_call_latency_mean")
            && failure
                .detail
                .contains("iterations must equal 2000 (observed=0)")
    }));
}

#[test]
fn pijs_gate_reader_requires_exact_canonical_iteration_count() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let mut record = valid_pijs_gate_record(tmp.path(), 1);
    record["iterations"] = json!(PIJS_REGRESSION_GATE_ITERATIONS - 1);
    record["total_calls"] = json!(PIJS_REGRESSION_GATE_ITERATIONS - 1);
    write_pijs_workload_records(&path, &[record]);

    assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, None);
    let failures = evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
    assert!(failures.iter().any(|failure| {
        failure.budget_name.as_deref() == Some("tool_call_latency_mean")
            && failure
                .detail
                .contains("iterations must equal 2000 (observed=1999)")
    }));
}

#[test]
fn pijs_gate_reader_rejects_unverified_perf_profile_claim() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let mut record = valid_pijs_gate_record(tmp.path(), 1);
    record["build_profile_verified"] = json!(false);
    write_pijs_workload_records(&path, &[record]);

    assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, None);
    let failures = evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
    assert!(failures.iter().any(|failure| {
        failure.budget_name.as_deref() == Some("tool_call_latency_mean")
            && failure
                .detail
                .contains("build_profile_verified must equal true")
    }));
}

#[test]
fn pijs_gate_reader_requires_nonempty_binary_path() {
    for binary_path in [None, Some("")] {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
        let mut record = valid_pijs_gate_record(tmp.path(), 1);
        match binary_path {
            Some(value) => record["binary_path"] = json!(value),
            None => {
                record
                    .as_object_mut()
                    .expect("PiJS fixture object")
                    .remove("binary_path");
            }
        }
        write_pijs_workload_records(&path, &[record]);

        assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, None);
        let failures =
            evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
        assert!(failures.iter().any(|failure| {
            failure.budget_name.as_deref() == Some("tool_call_latency_mean")
                && failure
                    .detail
                    .contains("binary_path must be a non-empty string")
        }));
    }
}

#[test]
fn pijs_gate_reader_derives_perf_profile_from_binary_path() {
    let cases = [
        (
            "/tmp/pi_agent_rust/target/release/examples/pijs_workload",
            "derived_profile=Some(\"release\")",
        ),
        (
            "/tmp/pi_agent_rust/bin/pijs_workload",
            "derived_profile=Some(\"bin\")",
        ),
        (
            "/tmp/pi_agent_rust/target/perf/examples",
            "must identify the pijs_workload executable",
        ),
    ];

    for (binary_path, expected_error) in cases {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
        let mut record = valid_pijs_gate_record(tmp.path(), 1);
        record["binary_path"] = json!(binary_path);
        write_pijs_workload_records(&path, &[record]);

        assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, None);
        let failures =
            evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
        assert!(failures.iter().any(|failure| {
            failure.budget_name.as_deref() == Some("tool_call_latency_mean")
                && failure.detail.contains(expected_error)
        }));
    }
}

#[test]
fn pijs_gate_reader_accepts_cargo_build_dir_layout_and_rejects_mismatched_hash() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let artifact_path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let valid_bin = tmp.path().join(
        "target/perf/build/pi_agent_rust/e128b87d788c3d90/out/pijs_workload-e128b87d788c3d90",
    );
    let mut rec_one = valid_pijs_gate_record(tmp.path(), 1);
    let mut rec_ten = valid_pijs_gate_record(tmp.path(), 10);
    retarget_pijs_record(&mut rec_one, &valid_bin, b"pijs-build-dir-binary");
    retarget_pijs_record(&mut rec_ten, &valid_bin, b"pijs-build-dir-binary");
    write_pijs_workload_records(&artifact_path, &[rec_one, rec_ten]);
    let failures = evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
    assert!(
        failures.is_empty(),
        "canonical Cargo build-dir perf binary must pass gate contract: {failures:?}"
    );

    // Mismatched hash directory vs binary disambiguator must fail closed.
    let mismatched_bin = tmp.path().join(
        "target/perf/build/pi_agent_rust/aaaaaaaaaaaaaaaa/out/pijs_workload-bbbbbbbbbbbbbbbb",
    );
    let mut bad_one = valid_pijs_gate_record(tmp.path(), 1);
    let mut bad_ten = valid_pijs_gate_record(tmp.path(), 10);
    retarget_pijs_record(&mut bad_one, &mismatched_bin, b"pijs-mismatched");
    retarget_pijs_record(&mut bad_ten, &mismatched_bin, b"pijs-mismatched");
    write_pijs_workload_records(&artifact_path, &[bad_one, bad_ten]);
    let bad_failures =
        evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
    assert!(bad_failures.iter().any(|failure| {
        failure
            .detail
            .contains("must identify the pijs_workload executable")
    }));
}

#[test]
fn pijs_gate_reader_requires_precise_mean_latency_metric() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let mut record = valid_pijs_gate_record(tmp.path(), 1);
    record
        .as_object_mut()
        .expect("PiJS fixture object")
        .remove("per_call_us_f64");
    write_pijs_workload_records(&path, &[record]);

    assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, None);
    let failures = evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
    assert!(failures.iter().any(|failure| {
        failure.budget_name.as_deref() == Some("tool_call_latency_mean")
            && failure
                .detail
                .contains("per_call_us_f64 must contain a finite positive metric")
    }));
}

#[test]
fn pijs_gate_reader_rejects_debug_preview_native_and_explicitly_ineligible_rows() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let mut debug = valid_pijs_gate_record(tmp.path(), 1);
    debug["build_profile"] = json!("debug");
    let mut preview = valid_pijs_gate_record(tmp.path(), 1);
    preview["runtime_engine"] = json!("native_rust_preview");
    let mut native = valid_pijs_gate_record(tmp.path(), 1);
    native["runtime_engine"] = json!("native_rust_runtime");
    let mut ineligible = valid_pijs_gate_record(tmp.path(), 1);
    ineligible["eligible_for_regression_gate"] = json!(false);
    write_pijs_workload_records(&path, &[debug, preview, native, ineligible]);

    assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, None);
}

#[test]
fn pijs_gate_reader_rejects_invalid_eligible_row_even_with_valid_quickjs_row() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let mut preview = valid_pijs_gate_record(tmp.path(), 1);
    preview["runtime_engine"] = json!("native_rust_preview");
    preview["per_call_us_f64"] = json!(0.01);
    let valid = valid_pijs_gate_record(tmp.path(), 1);
    write_pijs_workload_records(&path, &[preview, valid]);

    assert_eq!(read_pijs_workload_mean_latency(tmp.path()).0, None);
}

#[test]
fn pijs_gate_reader_fails_closed_on_invalid_canonical_artifact() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let canonical = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let fallback = tmp
        .path()
        .join("target/perf/release/pijs_workload_release.jsonl");
    let mut invalid = valid_pijs_gate_record(tmp.path(), 1);
    invalid["confidence"] = json!("medium");
    write_pijs_workload_records(&canonical, &[invalid]);
    write_pijs_workload_records(&fallback, &[valid_pijs_gate_record(tmp.path(), 1)]);

    let (latency, source) = read_pijs_workload_mean_latency(tmp.path());
    assert_eq!(latency, None);
    assert_eq!(
        source,
        "no admissible pijs_workload pair in cargo-target[0]://perf/perf/pijs_workload_perf.jsonl: confidence must equal \"high\" (observed=Some(\"medium\"))"
    );
}

#[test]
fn pijs_gate_reader_rejects_mixed_valid_and_corrupt_jsonl() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let path = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let latency = valid_pijs_gate_record(tmp.path(), 1);
    let throughput = valid_pijs_gate_record(tmp.path(), 10);
    std::fs::create_dir_all(path.parent().expect("artifact parent"))
        .expect("create artifact directory");
    std::fs::write(&path, format!("{latency}\n{{not-json\n{throughput}\n"))
        .expect("write mixed-validity artifact");

    let (actual, source) = read_pijs_workload_mean_latency(tmp.path());
    assert_eq!(actual, None);
    assert!(source.contains("line 2 is not valid JSON"), "{source}");
    let failures = evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
    assert_eq!(failures.len(), 2);
    assert!(failures.iter().all(|failure| {
        failure.contract_id == "invalid_pijs_workload_artifact"
            && failure.detail.contains("line 2 is not valid JSON")
    }));
}

#[test]
fn pijs_gate_freshness_is_bound_to_selected_canonical_artifact() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let canonical = tmp.path().join("target/perf/perf/pijs_workload_perf.jsonl");
    let fallback = tmp
        .path()
        .join("target/perf/release/pijs_workload_release.jsonl");
    let stale = (chrono::Utc::now() - chrono::TimeDelta::hours(48)).to_rfc3339();
    let mut canonical_latency = valid_pijs_gate_record(tmp.path(), 1);
    let mut canonical_throughput = valid_pijs_gate_record(tmp.path(), 10);
    canonical_latency["timestamp"] = json!(stale);
    canonical_throughput["timestamp"] = json!(stale);
    write_pijs_workload_records(&canonical, &[canonical_latency, canonical_throughput]);
    write_pijs_workload_records(
        &fallback,
        &[
            valid_pijs_gate_record(tmp.path(), 1),
            valid_pijs_gate_record(tmp.path(), 10),
        ],
    );
    filetime::set_file_mtime(&canonical, filetime::FileTime::from_unix_time(1, 0))
        .expect("make canonical artifact stale");

    let (actual, source) = read_pijs_workload_mean_latency(tmp.path());
    assert_eq!(actual, None);
    assert!(
        source.contains(
            "selected artifact cargo-target[0]://perf/perf/pijs_workload_perf.jsonl is stale"
        ),
        "{source}"
    );
    let failures = evaluate_pijs_workload_gate_contract(tmp.path(), DEFAULT_MAX_ARTIFACT_AGE_HOURS);
    assert_eq!(failures.len(), 2);
    assert!(failures.iter().all(|failure| {
        failure.contract_id == "missing_or_stale_budget_artifact"
            && failure
                .detail
                .contains("cargo-target[0]://perf/perf/pijs_workload_perf.jsonl is stale")
    }));
}

#[test]
fn check_extension_load_budget() {
    let budget = BUDGETS
        .iter()
        .find(|b| b.name == "ext_cold_load_simple_p95")
        .expect("ext_cold_load_simple_p95 budget should exist");

    let result = check_budget(budget);
    eprintln!(
        "[budget] {}: actual={:?} {} (threshold={} {}), status={}",
        result.budget_name,
        result.actual,
        result.unit,
        result.threshold,
        result.unit,
        result.status
    );

    if let Some(actual) = result.actual {
        assert!(
            actual <= budget.threshold,
            "extension cold load {actual}ms exceeds budget {}ms",
            budget.threshold
        );
    }
}

#[test]
fn budget_report_generation_is_explicitly_opt_in() {
    assert!(!budget_report_generation_enabled(None));
    assert!(!budget_report_generation_enabled(Some("")));
    assert!(!budget_report_generation_enabled(Some("0")));
    assert!(budget_report_generation_enabled(Some("1")));
}

#[test]
fn blocked_sentinel_is_independent_of_artifact_roots_and_contents() {
    let first = tempfile::tempdir().expect("first fixture root");
    let second = tempfile::tempdir().expect("second fixture root");
    let first_artifact = first
        .path()
        .join("target/criterion/startup/version/warm/new/estimates.json");
    std::fs::create_dir_all(first_artifact.parent().expect("first artifact parent"))
        .expect("create first artifact parent");
    std::fs::write(&first_artifact, r#"{"mean":{"point_estimate":1.0}}"#)
        .expect("write first ambient artifact");
    let second_artifact = second.path().join("target/perf/pijs_workload.jsonl");
    std::fs::create_dir_all(second_artifact.parent().expect("second artifact parent"))
        .expect("create second artifact parent");
    std::fs::write(&second_artifact, "not-json\n").expect("write second ambient artifact");
    assert_eq!(
        display_source_path(first.path(), &first_artifact),
        "cargo-target[0]://criterion/startup/version/warm/new/estimates.json"
    );
    assert_eq!(
        display_source_path(second.path(), &second_artifact),
        "cargo-target[0]://perf/pijs_workload.jsonl"
    );

    let lineage = BudgetSummaryLineage {
        generated_at: "2026-08-05T17:00:00.000Z",
        source_commit: None,
        run_id: None,
        correlation_id: None,
        strict_mode: false,
    };
    let (first_results, first_failures) = evaluate_budget_report(first.path(), &lineage);
    let (second_results, second_failures) = evaluate_budget_report(second.path(), &lineage);
    let first_summary = budget_summary_value(&lineage, &first_results, &first_failures);
    let second_summary = budget_summary_value(&lineage, &second_results, &second_failures);

    assert_eq!(first_summary, second_summary);

    // The property this test is named for is independence from the artifact
    // roots, and it still holds: the blocked path derives its failures from the
    // static BUDGETS list, never from anything on disk. It used to assert the
    // list was empty, which pinned the shape rather than the property — and an
    // empty list is what made the blocked artifact fail the v2 contract, which
    // requires a data-less control-governed budget to name its missing control.
    let failure_ids = |failures: &[DataContractFailure]| {
        let mut pairs: Vec<(String, Option<String>)> = failures
            .iter()
            .map(|failure| (failure.contract_id.clone(), failure.budget_name.clone()))
            .collect();
        pairs.sort();
        pairs
    };
    assert_eq!(
        failure_ids(&first_failures),
        failure_ids(&second_failures),
        "blocked data-contract failures must not depend on the artifact root"
    );
    let mut expected: Vec<(String, Option<String>)> = BUDGETS
        .iter()
        .filter_map(|budget| {
            blocked_measurement_control_contract_id(budget.name)
                .map(|id| (id.to_string(), Some(budget.name.to_string())))
        })
        .collect();
    expected.sort();
    assert_eq!(
        failure_ids(&first_failures),
        expected,
        "blocked mode must name exactly the absent measurement controls"
    );
    assert_eq!(first_summary["pass"].as_u64(), Some(0));
    assert_eq!(first_summary["fail"].as_u64(), Some(0));
    assert_eq!(
        first_summary["no_data"].as_u64(),
        Some(BUDGETS.len() as u64)
    );
    assert!(first_results.iter().all(|result| {
        result.actual.is_none()
            && result.status == "NO_DATA"
            && result.source == "not evaluated: authoritative benchmark lineage is incomplete"
    }));
}

#[test]
fn clean_source_commit_rejects_hidden_index_flags_and_untracked_files() {
    fn git(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let repo = tempfile::tempdir().expect("temporary git repository");
    git(repo.path(), &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.path().join("tracked.txt"), "tracked\n").expect("write tracked file");
    git(repo.path(), &["add", "tracked.txt"]);
    git(
        repo.path(),
        &[
            "-c",
            "user.name=Pi Test",
            "-c",
            "user.email=pi-test@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "initial",
        ],
    );
    assert!(clean_source_commit(repo.path()).is_some());

    git(
        repo.path(),
        &["update-index", "--skip-worktree", "tracked.txt"],
    );
    assert_eq!(clean_source_commit(repo.path()), None);
    git(
        repo.path(),
        &["update-index", "--no-skip-worktree", "tracked.txt"],
    );
    git(
        repo.path(),
        &["update-index", "--assume-unchanged", "tracked.txt"],
    );
    assert_eq!(clean_source_commit(repo.path()), None);
    git(
        repo.path(),
        &["update-index", "--no-assume-unchanged", "tracked.txt"],
    );
    assert!(clean_source_commit(repo.path()).is_some());

    let nested = repo.path().join("untracked/nested.txt");
    std::fs::create_dir_all(nested.parent().expect("nested parent"))
        .expect("create untracked directory");
    std::fs::write(nested, "untracked\n").expect("write untracked file");
    assert_eq!(clean_source_commit(repo.path()), None);
}

/// A benchmark run must stay bindable while the tracker database is written
/// underneath it, which on this project it continuously is. Without this,
/// `generate_budget_report` records `source_commit: null` whenever a bead is
/// written mid-run, and the resulting artifact is unclaimable regardless of
/// what it measured.
#[test]
fn clean_source_commit_tolerates_live_tracker_writes_but_not_source_drift() {
    fn git(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let repo = tempfile::tempdir().expect("temporary git repository");
    git(repo.path(), &["init", "--quiet", "--initial-branch=main"]);
    std::fs::create_dir_all(repo.path().join(".beads")).expect("create tracker directory");
    std::fs::write(
        repo.path().join(".beads/issues.jsonl"),
        "{\"id\":\"seed\"}\n",
    )
    .expect("seed tracker export");
    std::fs::write(repo.path().join("tracked.txt"), "tracked\n").expect("write tracked file");
    git(repo.path(), &["add", "--all"]);
    git(
        repo.path(),
        &[
            "-c",
            "user.name=Pi Test",
            "-c",
            "user.email=pi-test@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "initial",
        ],
    );
    let bound = clean_source_commit(repo.path()).expect("clean tree binds");

    // Modified export, untracked journal, and a staged export all stand in for
    // the ways the daemon and the auto-commit sweeper touch `.beads/` mid-run.
    std::fs::write(
        repo.path().join(".beads/issues.jsonl"),
        "{\"id\":\"seed\"}\n{\"id\":\"written-mid-run\"}\n",
    )
    .expect("rewrite tracker export");
    std::fs::write(repo.path().join(".beads/beads.db-wal-cert"), "cert\n")
        .expect("write untracked tracker artifact");
    assert_eq!(
        clean_source_commit(repo.path()).as_deref(),
        Some(bound.as_str()),
        "live tracker writes must not un-bind the source commit"
    );
    git(repo.path(), &["add", "--", ".beads"]);
    assert_eq!(
        clean_source_commit(repo.path()).as_deref(),
        Some(bound.as_str()),
        "a staged tracker export must not un-bind the source commit either"
    );

    // The exemption is exactly the tracker prefix: real drift still un-binds.
    std::fs::write(repo.path().join("tracked.txt"), "drifted\n").expect("drift the source");
    assert_eq!(clean_source_commit(repo.path()), None);
}

#[test]
fn claim_readiness_requires_complete_strict_same_run_evidence() {
    assert!(
        claim_readiness_blockers(
            true,
            Some("0123456789abcdef0123456789abcdef01234567"),
            Some("release-run"),
            Some("release-run"),
            4,
            4,
            0,
            0,
            0,
            0,
            0,
        )
        .is_empty()
    );

    assert_eq!(
        claim_readiness_blockers(
            false,
            None,
            None,
            Some("different-run"),
            4,
            3,
            1,
            1,
            2,
            3,
            2,
        ),
        vec![
            "budget_data_missing",
            "budget_failed",
            "ci_budget_data_missing",
            "ci_budget_failed",
            "correlation_id_missing",
            "data_contract_failure",
            "run_id_missing",
            "source_commit_unbound",
            "strict_mode_disabled",
        ]
    );

    assert_eq!(
        claim_readiness_blockers(
            true,
            Some("0123456789abcdef0123456789abcdef01234567"),
            Some("release-run"),
            Some("release-run"),
            4,
            4,
            0,
            0,
            1,
            0,
            0,
        ),
        vec!["budget_failed"],
        "a non-CI budget failure must block blanket performance claims",
    );
    assert_eq!(
        claim_readiness_blockers(
            true,
            Some("0123456789abcdef0123456789abcdef01234567"),
            Some("release-run"),
            Some("release-run"),
            4,
            4,
            0,
            0,
            0,
            1,
            0,
        ),
        vec!["budget_data_missing"],
        "missing data for a non-CI budget must block blanket performance claims",
    );
}

#[test]
fn checked_in_budget_summary_matches_fresh_canonical_evaluation_exactly() {
    let root = project_root();
    let summary_path = root.join("tests/perf/reports/budget_summary.json");
    let summary_text = std::fs::read_to_string(&summary_path)
        .unwrap_or_else(|err| panic!("read {}: {err}", summary_path.display()));
    assert!(
        summary_text.ends_with('\n') && !summary_text.ends_with("\n\n"),
        "checked-in budget summary must end with exactly one newline"
    );
    let checked_in: Value =
        serde_json::from_str(&summary_text).expect("checked-in budget summary must be valid JSON");
    assert_eq!(
        checked_in.get("schema").and_then(Value::as_str),
        Some("pi.perf.budget_summary.v2")
    );

    let generated_at = checked_in
        .get("generated_at")
        .and_then(Value::as_str)
        .expect("budget summary generated_at");
    let parsed_generated_at = chrono::DateTime::parse_from_rfc3339(generated_at)
        .expect("budget summary generated_at must be RFC3339")
        .with_timezone(&chrono::Utc);
    assert_eq!(
        parsed_generated_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        generated_at,
        "budget summary generated_at must use canonical millisecond UTC form"
    );

    let optional_string = |field: &str| match checked_in.get(field) {
        Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.as_str()),
        _ => panic!("budget summary {field} must be null or a non-empty string"),
    };
    let source_commit = optional_string("source_commit");
    if let Some(source_commit) = source_commit {
        assert!(
            source_commit.len() == 40
                && source_commit
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                && !source_commit.bytes().all(|byte| byte == b'0'),
            "budget summary source_commit must be a full lowercase nonzero Git SHA"
        );
    }
    let run_id = optional_string("run_id");
    let correlation_id = optional_string("correlation_id");
    assert_eq!(
        run_id, correlation_id,
        "budget summary run and correlation identity must be identical"
    );
    let strict_mode = checked_in
        .get("strict_mode")
        .and_then(Value::as_bool)
        .expect("budget summary strict_mode");

    let lineage = BudgetSummaryLineage {
        generated_at,
        source_commit,
        run_id,
        correlation_id,
        strict_mode,
    };
    let (fresh_results, fresh_failures) = evaluate_budget_report(&root, &lineage);
    let expected = budget_summary_value(&lineage, &fresh_results, &fresh_failures);
    assert_eq!(
        checked_in, expected,
        "checked-in budget summary must exactly match fresh definitions, results, failures, counts, lineage, and readiness"
    );

    let events_path = root.join("tests/perf/reports/budget_events.jsonl");
    let events_text = std::fs::read_to_string(&events_path)
        .unwrap_or_else(|err| panic!("read {}: {err}", events_path.display()));
    let checked_events = events_text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            serde_json::from_str::<Value>(line).unwrap_or_else(|err| {
                panic!(
                    "{} line {} is not valid JSON: {err}",
                    events_path.display(),
                    index + 1
                )
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        Value::Array(checked_events),
        expected["budget_results"],
        "checked-in budget events must exactly match the canonical summary results"
    );

    if !benchmark_lineage_is_authoritative(&lineage) {
        let markdown_path = root.join("tests/perf/reports/PERF_BUDGETS.md");
        let markdown = std::fs::read_to_string(&markdown_path)
            .unwrap_or_else(|err| panic!("read {}: {err}", markdown_path.display()));
        assert!(
            markdown.contains(
                "## Failing Data Contracts\n\n- Not evaluated: authoritative benchmark lineage is incomplete."
            ),
            "blocked sentinel Markdown must not imply that data contracts were evaluated cleanly"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn generate_budget_report() {
    if !budget_report_generation_requested() {
        eprintln!(
            "[budget] Report generation skipped; set PI_GENERATE_PERF_BUDGET_REPORT=1 to write tracked reports"
        );
        return;
    }
    let root = project_root();
    // Capture source/run identity before mutating any tracked report. Otherwise
    // a clean, claim-ready generation would make itself appear dirty.
    let strict_mode = perf_strict_mode();
    let source_commit = clean_source_commit(&root);
    let run_id = perf_run_id();
    let generated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let lineage = BudgetSummaryLineage {
        generated_at: &generated_at,
        source_commit: source_commit.as_deref(),
        run_id: run_id.as_deref(),
        correlation_id: run_id.as_deref(),
        strict_mode,
    };
    let (results, data_contract_failures) = evaluate_budget_report(&root, &lineage);
    let reports_dir = root.join("tests/perf/reports");
    let _ = std::fs::create_dir_all(&reports_dir);

    // ── Write JSONL ──
    let jsonl_path = reports_dir.join("budget_events.jsonl");
    let jsonl: String = results
        .iter()
        .map(|r| serde_json::to_string(r).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&jsonl_path, format!("{jsonl}\n")).expect("write budget_events.jsonl");

    // ── Write summary JSON ──
    let pass_count = results.iter().filter(|r| r.status == "PASS").count();
    let fail_count = results.iter().filter(|r| r.status == "FAIL").count();
    let no_data_count = results.iter().filter(|r| r.status == "NO_DATA").count();
    let ci_enforced_count = BUDGETS.iter().filter(|b| b.ci_enforced).count();
    let ci_results: Vec<_> = results.iter().filter(|result| result.ci_enforced).collect();
    let ci_with_data_count = ci_results
        .iter()
        .filter(|result| result.actual.is_some())
        .count();
    let ci_fail_count = ci_results
        .iter()
        .filter(|result| result.status == "FAIL")
        .count();
    let ci_no_data_count = ci_results
        .iter()
        .filter(|result| result.status == "NO_DATA")
        .count();
    let data_contract_failures_count = data_contract_failures.len();
    let run_id_json = run_id.as_deref();
    let run_id_label = run_id.as_deref().unwrap_or("not set").to_string();
    let correlation_id = run_id.as_deref();
    let readiness_blockers = claim_readiness_blockers(
        strict_mode,
        source_commit.as_deref(),
        run_id_json,
        correlation_id,
        ci_enforced_count,
        ci_with_data_count,
        ci_fail_count,
        ci_no_data_count,
        fail_count,
        no_data_count,
        data_contract_failures_count,
    );
    let claims_authorized = readiness_blockers.is_empty();
    let claim_readiness_status = if claims_authorized {
        "claim_ready"
    } else {
        "blocked"
    };
    let summary = budget_summary_value(&lineage, &results, &data_contract_failures);

    let summary_path = reports_dir.join("budget_summary.json");
    std::fs::write(
        &summary_path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&summary).unwrap_or_default()
        ),
    )
    .expect("write budget_summary.json");

    // ── Write Markdown ──
    let mut md = String::with_capacity(8 * 1024);

    md.push_str("# Performance Budgets\n\n");
    let _ = writeln!(md, "> Generated: {generated_at}\n");
    let _ = writeln!(md, "> Run ID: {run_id_label}\n");
    let _ = writeln!(
        md,
        "> Source commit: {}\n",
        source_commit.as_deref().unwrap_or("not bound (dirty tree)")
    );
    let _ = writeln!(md, "> Strict mode: {strict_mode}\n");
    let _ = writeln!(md, "> Claim readiness: {claim_readiness_status}\n");

    md.push_str("## Summary\n\n");
    md.push_str("| Metric | Value |\n");
    md.push_str("|---|---|\n");
    let _ = writeln!(md, "| Total budgets | {} |", BUDGETS.len());
    let _ = writeln!(md, "| CI-enforced | {ci_enforced_count} |");
    let _ = writeln!(md, "| CI-enforced with data | {ci_with_data_count} |");
    let _ = writeln!(md, "| CI-enforced FAIL | {ci_fail_count} |");
    let _ = writeln!(md, "| CI-enforced NO_DATA | {ci_no_data_count} |");
    let _ = writeln!(md, "| PASS | {pass_count} |");
    let _ = writeln!(md, "| FAIL | {fail_count} |");
    let _ = writeln!(md, "| No data | {no_data_count} |\n");
    let _ = writeln!(
        md,
        "| Failing data contracts | {data_contract_failures_count} |\n"
    );

    md.push_str("## Claim Readiness\n\n");
    if claims_authorized {
        md.push_str("Performance claims are authorized by this evidence set.\n\n");
    } else {
        md.push_str("Performance claims are blocked. Blocking reason codes:\n\n");
        for blocker in &readiness_blockers {
            let _ = writeln!(md, "- `{blocker}`");
        }
        md.push('\n');
    }

    // Group by category
    let categories = [
        "startup",
        "extension",
        "tool_call",
        "event_dispatch",
        "context_intelligence",
        "policy",
        "memory",
        "binary",
        "protocol",
    ];

    for cat in &categories {
        let cat_budgets: Vec<_> = BUDGETS.iter().filter(|b| b.category.eq(*cat)).collect();
        if cat_budgets.is_empty() {
            continue;
        }

        let _ = writeln!(md, "## {}\n", capitalize(cat));
        md.push_str("| Budget | Metric | Comparison | Threshold | Actual | Status | CI |\n");
        md.push_str("|---|---|---|---|---|---|---|\n");

        for budget in &cat_budgets {
            let Some(result) = results.iter().find(|r| r.budget_name.eq(budget.name)) else {
                let _ = writeln!(
                    md,
                    "| {} | {} | {} | {} {} | - | NO_DATA | {} |",
                    budget.name,
                    budget.metric,
                    budget.comparison.symbol(),
                    format_value(budget.threshold, budget.unit),
                    budget.unit,
                    if budget.ci_enforced { "yes" } else { "no" }
                );
                continue;
            };
            let actual_str = result
                .actual
                .map_or_else(|| "-".to_string(), |v| format_value(v, budget.unit));
            let ci_str = if budget.ci_enforced { "Yes" } else { "No" };

            let _ = writeln!(
                md,
                "| `{}` | {} | {} | {} {} | {} | {} | {} |",
                budget.name,
                budget.metric,
                budget.comparison.symbol(),
                budget.threshold,
                budget.unit,
                actual_str,
                result.status,
                ci_str,
            );
        }
        md.push('\n');
    }

    md.push_str("## Failing Data Contracts\n\n");
    if !benchmark_lineage_is_authoritative(&lineage) {
        md.push_str("- Not evaluated: authoritative benchmark lineage is incomplete.\n\n");
    } else if data_contract_failures.is_empty() {
        md.push_str("- None\n\n");
    } else {
        for failure in &data_contract_failures {
            let budget_label = failure.budget_name.as_deref().unwrap_or("global");
            let _ = writeln!(
                md,
                "- `{}` (`{}`): {}",
                failure.contract_id, budget_label, failure.detail
            );
            let _ = writeln!(md, "  - Remediation: {}", failure.remediation);
        }
        md.push('\n');
    }

    // Methodology
    md.push_str("## Measurement Methodology\n\n");
    for budget in BUDGETS {
        let _ = writeln!(md, "- **`{}`**: {}", budget.name, budget.methodology);
    }
    md.push('\n');

    md.push_str("## CI Enforcement\n\n");
    md.push_str("CI-enforced budgets are checked on every PR. A budget violation ");
    md.push_str("blocks the PR from merging. Non-CI budgets are informational and ");
    md.push_str("checked in nightly runs.\n\n");
    md.push_str("```bash\n");
    md.push_str("# Run budget checks\n");
    md.push_str("cargo test --test perf_budgets -- --nocapture\n\n");
    md.push_str("# Generate full budget report\n");
    md.push_str("PI_GENERATE_PERF_BUDGET_REPORT=1 cargo test --test perf_budgets generate_budget_report -- --nocapture\n");
    md.push_str("```\n");

    let md_path = reports_dir.join("PERF_BUDGETS.md");
    std::fs::write(&md_path, &md).expect("write PERF_BUDGETS.md");

    // Print summary
    eprintln!("\n=== Performance Budget Report ===");
    eprintln!("  Total: {}", BUDGETS.len());
    eprintln!("  PASS:  {pass_count}");
    eprintln!("  FAIL:  {fail_count}");
    eprintln!("  N/A:   {no_data_count}");
    eprintln!("  Data contract failures: {data_contract_failures_count}");
    eprintln!("  Reports:");
    eprintln!("    {}", md_path.display());
    eprintln!("    {}", summary_path.display());
    eprintln!("    {}", jsonl_path.display());
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |c| {
        let upper: String = c.to_uppercase().collect();
        let rest: String = chars.collect();
        format!("{upper}{rest}")
    })
}

fn format_value(val: f64, unit: &str) -> String {
    match unit {
        "ms" | "MB" | "percent" => format!("{val:.1}"),
        "us" | "ns" | "calls/sec" => format!("{val:.0}"),
        _ => format!("{val:.2}"),
    }
}

#[test]
fn classify_budget_status_promotes_ci_no_data_to_fail_under_strict() {
    let budget = BUDGETS
        .iter()
        .find(|budget| budget.name == "tool_call_latency_mean")
        .expect("tool_call_latency_mean budget exists");
    assert_eq!(classify_budget_status(budget, None, false), "NO_DATA");
    assert_eq!(classify_budget_status(budget, None, true), "FAIL");
}

// Fixture helper; taking ownership keeps the many vec![...] call sites terse.
#[allow(clippy::needless_pass_by_value)]
fn write_post_generation_inventory_fixture(
    evidence_root: &Path,
    source_commit: &str,
    correlation_id: &str,
    entries: Vec<Value>,
) {
    let inventory = json!({
        "schema": "pi.perf.post_generation_evidence_inventory.v1",
        "source_commit": source_commit,
        "source_dirty": false,
        "correlation_id": correlation_id,
        "run_instance_id": "a".repeat(64),
        "entries": entries,
    });
    std::fs::write(
        evidence_root.join(POST_GENERATION_INVENTORY_FILE),
        serde_json::to_vec_pretty(&inventory).expect("serialize evidence inventory fixture"),
    )
    .expect("write evidence inventory fixture");
}

fn post_generation_inventory_entry(
    evidence_root: &Path,
    relative_path: &str,
    logical_input_id: &str,
) -> Value {
    let path = evidence_root.join(relative_path);
    json!({
        "logical_input_id": logical_input_id,
        "path": relative_path,
        "sha256": sha256_file(&path).expect("hash evidence inventory fixture"),
        "size_bytes": std::fs::metadata(path).expect("inspect evidence fixture").len(),
    })
}

fn write_complete_post_generation_input_fixture(evidence_root: &Path) -> Vec<Value> {
    POST_GENERATION_REQUIRED_INPUT_PATHS
        .iter()
        .map(|relative_path| {
            let path = evidence_root.join(relative_path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create evidence input parent");
            }
            if *relative_path == "post_generation_producer_admission.json" {
                let producers = [
                    ("bench_scenario", "bench_scenario_runner", "cargo_test"),
                    ("ext_bench_harness", "ext_bench_harness", "cargo_test"),
                    ("perf_bench_harness", "perf_bench_harness", "cargo_test"),
                    ("criterion_extensions", "extensions", "criterion"),
                    ("criterion_pijs", "pijs_workload", "criterion"),
                    ("criterion_system", "system", "criterion"),
                    (
                        "criterion_semantic_context",
                        "semantic_context",
                        "criterion",
                    ),
                ]
                .into_iter()
                .map(|(suite, target, kind)| {
                    json!({
                        "suite": suite,
                        "target": target,
                        "kind": kind,
                        "remote_execution_verified": true,
                        "remote_marker": "[RCH] remote fixture-worker (1.00s)",
                        "remote_worker": "fixture-worker",
                        "clean_overlay_receipt": format!(
                            "[RCH] clean-overlay receipt: base={} overlay-fingerprint={}",
                            "1234567890abcdef1234567890abcdef12345678",
                            "a".repeat(64),
                        ),
                        "overlay_fingerprint": "a".repeat(64),
                    })
                })
                .collect::<Vec<_>>();
                let support_checks = [
                    ("bench_schema", "bench_schema"),
                    ("perf_regression", "perf_regression"),
                    ("perf_comparison", "perf_comparison"),
                    ("perf_baseline_variance", "perf_baseline_variance"),
                ]
                .into_iter()
                .map(|(suite, target)| {
                    json!({
                        "suite": suite,
                        "target": target,
                        "kind": "cargo_test",
                        "remote_execution_verified": true,
                        "remote_marker": "[RCH] remote fixture-worker (1.00s)",
                        "remote_worker": "fixture-worker",
                        "clean_overlay_receipt": format!(
                            "[RCH] clean-overlay receipt: base={} overlay-fingerprint={}",
                            "1234567890abcdef1234567890abcdef12345678",
                            "a".repeat(64),
                        ),
                        "overlay_fingerprint": "a".repeat(64),
                    })
                })
                .collect::<Vec<_>>();
                let payload = json!({
                    "schema": "pi.perf.post_generation_producer_admission.v1",
                    "generated_at": "2026-08-26T00:00:00Z",
                    "source_commit": "1234567890abcdef1234567890abcdef12345678",
                    "source_dirty": false,
                    "correlation_id": "current-run",
                    "run_instance_id": evidence_root.file_name().and_then(OsStr::to_str),
                    "cargo_profile": "perf",
                    "proof_scope": "producer_execution_receipts",
                    "artifact_binding": "post_generation_evidence_inventory",
                    "status": "ready",
                    "failure_count": 0,
                    "failures": [],
                    "producers": producers,
                    "support_checks": support_checks,
                });
                std::fs::write(
                    &path,
                    serde_json::to_vec_pretty(&payload)
                        .expect("serialize producer admission fixture"),
                )
                .expect("write producer admission fixture");
            } else {
                std::fs::write(&path, format!("fixture:{relative_path}\n"))
                    .expect("write evidence input fixture");
            }
            post_generation_inventory_entry(
                evidence_root,
                relative_path,
                &format!("file:{relative_path}"),
            )
        })
        .collect()
}

#[test]
fn post_generation_policy_requires_one_confined_root_and_exact_lineage() {
    let project = tempfile::tempdir().expect("create fake project root");
    let evidence_root = project.path().join("evidence");
    std::fs::create_dir(&evidence_root).expect("create evidence root");
    let source_commit = "1234567890abcdef1234567890abcdef12345678";
    let policy = post_generation_evidence_policy_from_inputs(
        project.path(),
        Some(OsStr::new("1")),
        Some(OsStr::new("evidence")),
        None,
        Some(OsStr::new(source_commit)),
        Some(OsStr::new("current-run")),
        &[],
    )
    .expect("valid confined post-generation policy")
    .expect("post-generation policy");
    assert_eq!(policy.root, std::fs::canonicalize(&evidence_root).unwrap());
    assert_eq!(policy.expected_source_commit, source_commit);
    assert_eq!(policy.correlation_id, "current-run");

    for (alternate_roots, expected_commit, correlation_id, overrides, expected_error) in [
        (
            Some(OsStr::new("other")),
            Some(OsStr::new(source_commit)),
            Some(OsStr::new("current-run")),
            Vec::new(),
            "PERF_EVIDENCE_DIRS is forbidden",
        ),
        (
            None,
            Some(OsStr::new("short")),
            Some(OsStr::new("current-run")),
            Vec::new(),
            "full lowercase nonzero Git SHA-1",
        ),
        (
            None,
            Some(OsStr::new(source_commit)),
            Some(OsStr::new("")),
            Vec::new(),
            "CI_CORRELATION_ID must be a non-empty",
        ),
        (
            None,
            Some(OsStr::new(source_commit)),
            Some(OsStr::new("current-run")),
            vec!["PERF_RELEASE_BINARY_PATH"],
            "per-artifact evidence overrides are forbidden",
        ),
    ] {
        let error = post_generation_evidence_policy_from_inputs(
            project.path(),
            Some(OsStr::new("1")),
            Some(OsStr::new("evidence")),
            alternate_roots,
            expected_commit,
            correlation_id,
            &overrides,
        )
        .expect_err("invalid post-generation policy must fail closed");
        assert!(error.contains(expected_error), "unexpected error: {error}");
    }

    let outside = tempfile::tempdir().expect("create outside evidence root");
    let outside_error = post_generation_evidence_policy_from_inputs(
        project.path(),
        Some(OsStr::new("1")),
        Some(outside.path().as_os_str()),
        None,
        Some(OsStr::new(source_commit)),
        Some(OsStr::new("current-run")),
        &[],
    )
    .expect_err("outside evidence root must fail closed");
    assert!(outside_error.contains("confined beneath the project root"));

    let traversal_error = post_generation_evidence_policy_from_inputs(
        project.path(),
        Some(OsStr::new("1")),
        Some(OsStr::new("evidence/../evidence")),
        None,
        Some(OsStr::new(source_commit)),
        Some(OsStr::new("current-run")),
        &[],
    )
    .expect_err("parent traversal must fail closed");
    assert!(traversal_error.contains("must not contain '.' or '..'"));
}

#[cfg(unix)]
#[test]
fn post_generation_policy_rejects_symlinked_evidence_root_component() {
    use std::os::unix::fs::symlink;

    let project = tempfile::tempdir().expect("create fake project root");
    let real_root = project.path().join("real-evidence");
    std::fs::create_dir(&real_root).expect("create real evidence root");
    symlink(&real_root, project.path().join("linked-evidence"))
        .expect("create evidence-root symlink");
    let error = post_generation_evidence_policy_from_inputs(
        project.path(),
        Some(OsStr::new("1")),
        Some(OsStr::new("linked-evidence")),
        None,
        Some(OsStr::new("1234567890abcdef1234567890abcdef12345678")),
        Some(OsStr::new("current-run")),
        &[],
    )
    .expect_err("symlinked evidence root must fail closed");
    assert!(error.contains("symlink component"));
}

#[test]
fn post_generation_inventory_is_exact_digest_bound_and_lineage_bound() {
    let project = tempfile::tempdir().expect("create fake project root");
    let evidence_root = project.path().join("a".repeat(64));
    std::fs::create_dir(&evidence_root).expect("create evidence root");
    let source_commit = "1234567890abcdef1234567890abcdef12345678";
    let policy = PostGenerationEvidencePolicy {
        root: std::fs::canonicalize(&evidence_root).expect("canonical evidence root"),
        expected_source_commit: source_commit.to_string(),
        correlation_id: "current-run".to_string(),
    };
    let entries = write_complete_post_generation_input_fixture(&evidence_root);
    write_post_generation_inventory_fixture(
        &evidence_root,
        source_commit,
        "current-run",
        entries.clone(),
    );
    validate_post_generation_evidence_inventory(&policy).expect("valid evidence inventory");

    write_post_generation_inventory_fixture(
        &evidence_root,
        "ffffffffffffffffffffffffffffffffffffffff",
        "current-run",
        entries.clone(),
    );
    assert!(
        validate_post_generation_evidence_inventory(&policy)
            .expect_err("wrong source commit must fail")
            .contains("source_commit mismatch")
    );
    write_post_generation_inventory_fixture(
        &evidence_root,
        source_commit,
        "foreign-run",
        entries.clone(),
    );
    assert!(
        validate_post_generation_evidence_inventory(&policy)
            .expect_err("wrong correlation must fail")
            .contains("correlation_id mismatch")
    );

    write_post_generation_inventory_fixture(
        &evidence_root,
        source_commit,
        "current-run",
        entries.clone(),
    );
    let inventory_path = evidence_root.join(POST_GENERATION_INVENTORY_FILE);
    let mut invalid_lineage: Value = serde_json::from_slice(
        &std::fs::read(&inventory_path).expect("read inventory fixture for mutation"),
    )
    .expect("parse inventory fixture for mutation");
    invalid_lineage["source_dirty"] = json!(true);
    std::fs::write(
        &inventory_path,
        serde_json::to_vec_pretty(&invalid_lineage).expect("serialize dirty inventory"),
    )
    .expect("write dirty inventory");
    assert!(
        validate_post_generation_evidence_inventory(&policy)
            .expect_err("dirty source lineage must fail")
            .contains("source_dirty must equal false")
    );

    invalid_lineage["source_dirty"] = json!(false);
    invalid_lineage["run_instance_id"] = json!("foreign-run");
    std::fs::write(
        &inventory_path,
        serde_json::to_vec_pretty(&invalid_lineage).expect("serialize invalid run inventory"),
    )
    .expect("write invalid run inventory");
    assert!(
        validate_post_generation_evidence_inventory(&policy)
            .expect_err("invalid run-instance lineage must fail")
            .contains("run_instance_id must be 64 lowercase hex characters")
    );

    let mut wrong_digest = entries.clone();
    wrong_digest[0]["sha256"] = json!("f".repeat(64));
    write_post_generation_inventory_fixture(
        &evidence_root,
        source_commit,
        "current-run",
        wrong_digest,
    );
    assert!(
        validate_post_generation_evidence_inventory(&policy)
            .expect_err("digest mismatch must fail")
            .contains("metadata_mismatch")
    );

    std::fs::write(evidence_root.join("unlisted.json"), b"unlisted evidence\n")
        .expect("write unlisted evidence");
    write_post_generation_inventory_fixture(
        &evidence_root,
        source_commit,
        "current-run",
        entries.clone(),
    );
    assert!(
        validate_post_generation_evidence_inventory(&policy)
            .expect_err("unlisted evidence must fail")
            .contains("unlisted")
    );

    let mut unexpected_entry_set = entries.clone();
    unexpected_entry_set.push(post_generation_inventory_entry(
        &evidence_root,
        "unlisted.json",
        "file:unlisted.json",
    ));
    write_post_generation_inventory_fixture(
        &evidence_root,
        source_commit,
        "current-run",
        unexpected_entry_set,
    );
    assert!(
        validate_post_generation_evidence_inventory(&policy)
            .expect_err("unexpected logical input must fail")
            .contains("input contract mismatch")
    );

    let missing_entry_set = entries[1..].to_vec();
    write_post_generation_inventory_fixture(
        &evidence_root,
        source_commit,
        "current-run",
        missing_entry_set,
    );
    let missing_error = validate_post_generation_evidence_inventory(&policy)
        .expect_err("missing required logical input must fail");
    assert!(missing_error.contains("input contract mismatch") && missing_error.contains("missing"));

    let mut duplicate_entries = entries.clone();
    duplicate_entries.push(entries[0].clone());
    write_post_generation_inventory_fixture(
        &evidence_root,
        source_commit,
        "current-run",
        duplicate_entries,
    );
    assert!(
        validate_post_generation_evidence_inventory(&policy)
            .expect_err("duplicate logical input and path must fail")
            .contains("logical_input_id")
    );
}

#[test]
fn post_generation_inventory_rejects_fabricated_producer_remote_receipt() {
    let project = tempfile::tempdir().expect("create fake project root");
    let evidence_root = project.path().join("a".repeat(64));
    std::fs::create_dir(&evidence_root).expect("create evidence root");
    let source_commit = "1234567890abcdef1234567890abcdef12345678";
    let policy = PostGenerationEvidencePolicy {
        root: std::fs::canonicalize(&evidence_root).expect("canonical evidence root"),
        expected_source_commit: source_commit.to_string(),
        correlation_id: "current-run".to_string(),
    };
    let mut entries = write_complete_post_generation_input_fixture(&evidence_root);
    let admission_path = evidence_root.join("post_generation_producer_admission.json");
    let mut admission: Value = serde_json::from_slice(
        &std::fs::read(&admission_path).expect("read producer admission fixture"),
    )
    .expect("parse producer admission fixture");
    admission["producers"][0]["remote_marker"] = json!("[RCH] local (fixture fallback)");
    std::fs::write(
        &admission_path,
        serde_json::to_vec_pretty(&admission).expect("serialize mutated producer admission"),
    )
    .expect("write mutated producer admission");
    let admission_entry = entries
        .iter_mut()
        .find(|entry| entry["path"].as_str() == Some("post_generation_producer_admission.json"))
        .expect("producer admission inventory entry");
    *admission_entry = post_generation_inventory_entry(
        &evidence_root,
        "post_generation_producer_admission.json",
        "file:post_generation_producer_admission.json",
    );
    write_post_generation_inventory_fixture(&evidence_root, source_commit, "current-run", entries);

    assert!(
        validate_post_generation_evidence_inventory(&policy)
            .expect_err("a local fallback marker must not satisfy producer admission")
            .contains("invalid remote proof metadata")
    );
}

#[test]
fn post_generation_inventory_rejects_fabricated_support_check_remote_receipt() {
    let project = tempfile::tempdir().expect("create fake project root");
    let evidence_root = project.path().join("a".repeat(64));
    std::fs::create_dir(&evidence_root).expect("create evidence root");
    let source_commit = "1234567890abcdef1234567890abcdef12345678";
    let policy = PostGenerationEvidencePolicy {
        root: std::fs::canonicalize(&evidence_root).expect("canonical evidence root"),
        expected_source_commit: source_commit.to_string(),
        correlation_id: "current-run".to_string(),
    };
    let mut entries = write_complete_post_generation_input_fixture(&evidence_root);
    let admission_path = evidence_root.join("post_generation_producer_admission.json");
    let mut admission: Value = serde_json::from_slice(
        &std::fs::read(&admission_path).expect("read producer admission fixture"),
    )
    .expect("parse producer admission fixture");
    admission["support_checks"][0]["remote_marker"] = json!("[RCH] local (fixture fallback)");
    std::fs::write(
        &admission_path,
        serde_json::to_vec_pretty(&admission).expect("serialize mutated support-check admission"),
    )
    .expect("write mutated support-check admission");
    let admission_entry = entries
        .iter_mut()
        .find(|entry| entry["path"].as_str() == Some("post_generation_producer_admission.json"))
        .expect("producer admission inventory entry");
    *admission_entry = post_generation_inventory_entry(
        &evidence_root,
        "post_generation_producer_admission.json",
        "file:post_generation_producer_admission.json",
    );
    write_post_generation_inventory_fixture(&evidence_root, source_commit, "current-run", entries);

    assert!(
        validate_post_generation_evidence_inventory(&policy)
            .expect_err("a local support-check fallback marker must not satisfy admission")
            .contains("invalid remote proof metadata")
    );
}

#[test]
fn idle_memory_budget_rejects_test_harness_rss_as_release_evidence() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let (actual, source) = read_idle_memory_rss(tmp.path());
    assert_eq!(actual, None);
    assert!(source.contains("measurement control is missing"));
    let budget = BUDGETS
        .iter()
        .find(|budget| budget.name == "idle_memory_rss")
        .expect("idle-memory budget");
    assert_eq!(classify_budget_status(budget, actual, true), "FAIL");
    assert_eq!(
        check_budget_with_strict_at_root(budget, true, tmp.path()).status,
        "NO_DATA"
    );
}

#[derive(Serialize)]
struct IdleRssFixtureBenchEnv {
    os: String,
    arch: String,
    cpu_brand: String,
    cpu_cores: usize,
    mem_total_mb: u64,
    governor: String,
    turbo_boost: String,
    aslr: String,
    thp: String,
    noise_score: u8,
    config_hash: String,
}

fn write_idle_rss_control_fixture(root: &Path) -> PathBuf {
    let binary_path = root.join("target/release/pi");
    std::fs::create_dir_all(binary_path.parent().expect("binary parent"))
        .expect("create binary directory");
    std::fs::write(&binary_path, b"fixture release pi").expect("write fixture release binary");
    let binary_path = std::fs::canonicalize(binary_path).expect("canonical fixture binary");
    let control_path = root.join("target/perf/release_evidence/idle_memory_rss.json");
    std::fs::create_dir_all(control_path.parent().expect("control parent"))
        .expect("create control directory");
    let bench_env = IdleRssFixtureBenchEnv {
        os: "Linux".to_string(),
        arch: "x86_64".to_string(),
        cpu_brand: "fixture cpu".to_string(),
        cpu_cores: 8,
        mem_total_mb: 16_384,
        governor: "performance".to_string(),
        turbo_boost: "disabled".to_string(),
        aslr: "full".to_string(),
        thp: "never".to_string(),
        noise_score: 1,
        config_hash: "a".repeat(64),
    };
    let bench_env_sha256 = pi::package_manager::hex_encode(&Sha256::digest(
        serde_json::to_vec(
            &serde_json::to_value(&bench_env).expect("normalize fixture benchmark environment"),
        )
        .expect("serialize fixture benchmark environment"),
    ));
    let control = json!({
        "schema": "pi.perf.idle_rss_measurement.v1",
        "generated_at": "2026-08-24T00:00:00Z",
        "run_id": "fixture-run",
        "correlation_id": "fixture-run",
        "source_commit": "1234567890abcdef1234567890abcdef12345678",
        "source_dirty": false,
        "pid": 5004,
        "process_name": "pi",
        "allocator": "system",
        "binary_path": binary_path,
        "binary_sha256": sha256_file(&binary_path).expect("hash fixture binary"),
        "rss_bytes": 24_117_248,
        "idle_state": "startup_before_user_input",
        "cargo_profile": "release",
        "build_command": "cargo build --bin pi --release",
        "sample_count": 5,
        "samples": [
            {"pid": 5000, "process_name": "pi", "rss_bytes": 20_971_520},
            {"pid": 5001, "process_name": "pi", "rss_bytes": 22_020_096},
            {"pid": 5002, "process_name": "pi", "rss_bytes": 23_068_672},
            {"pid": 5003, "process_name": "pi", "rss_bytes": 22_544_384},
            {"pid": 5004, "process_name": "pi", "rss_bytes": 24_117_248}
        ],
        "rss_spread_bytes": 3_145_728,
        "settle_ms": 1_000,
        "bench_env_source": "benches/bench_env.rs",
        "bench_env": bench_env,
        "bench_env_sha256": bench_env_sha256
    });
    std::fs::write(
        &control_path,
        serde_json::to_vec(&control).expect("serialize idle RSS fixture control"),
    )
    .expect("write idle RSS fixture control");
    control_path
}

#[test]
fn idle_memory_budget_consumes_multi_sample_release_control() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let control_path = write_idle_rss_control_fixture(tmp.path());
    let (actual, source) = read_idle_memory_rss(tmp.path());
    assert_eq!(actual, Some(23.0));
    assert!(source.contains("#control=idle_rss_v1;"));
    assert!(source.contains("sample_count=5;rss_spread_bytes=3145728;settle_ms=1000;"));
    assert!(source.contains("governor=performance;noise_score=1"));

    let mut control: Value = serde_json::from_slice(
        &std::fs::read(&control_path).expect("read idle RSS fixture control"),
    )
    .expect("parse idle RSS fixture control");
    control["samples"] = json!([
        {"pid": 5000, "process_name": "pi", "rss_bytes": 20_971_520},
        {"pid": 5001, "process_name": "pi", "rss_bytes": 22_020_096},
        {"pid": 5002, "process_name": "pi", "rss_bytes": 23_068_672},
        {"pid": 5003, "process_name": "pi", "rss_bytes": 22_544_384}
    ]);
    control["sample_count"] = json!(4);
    std::fs::write(
        &control_path,
        serde_json::to_vec(&control).expect("serialize mutated idle RSS control"),
    )
    .expect("write mutated idle RSS control");
    let (actual, source) = read_idle_memory_rss(tmp.path());
    assert_eq!(actual, None);
    assert!(source.contains("sample_count >= 5"));
}

#[test]
fn artifact_contract_flags_stale_evidence() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let artifact_path = tmp.path().join("artifact.json");
    std::fs::write(&artifact_path, "{}\n").expect("write artifact");
    std::thread::sleep(std::time::Duration::from_millis(25));

    let violation = evaluate_artifact_contract(tmp.path(), &[artifact_path], 0.000001)
        .expect("stale artifact violation expected");
    assert!(
        violation.contains("stale/invalid"),
        "expected stale violation text, got: {violation}"
    );
}

fn write_binary_size_control_fixture(root: &Path, source_dirty: bool) -> PathBuf {
    let binary_path = root.join("target/release/pi");
    std::fs::create_dir_all(binary_path.parent().expect("binary parent"))
        .expect("create binary directory");
    std::fs::write(&binary_path, b"fixture release pi").expect("write fixture release binary");
    let binary_path = std::fs::canonicalize(binary_path).expect("canonical fixture binary");
    let control_path = root.join("target/perf/release_evidence/binary_size_measurement.json");
    std::fs::create_dir_all(control_path.parent().expect("control parent"))
        .expect("create control directory");
    let control = json!({
        "schema": "pi.perf.binary_size_measurement.v1",
        "generated_at": "2026-08-24T00:00:00Z",
        "run_id": "fixture-run",
        "correlation_id": "fixture-run",
        "source_commit": "1234567890abcdef1234567890abcdef12345678",
        "source_dirty": source_dirty,
        "binary_path": binary_path,
        "binary_sha256": sha256_file(&binary_path).expect("hash fixture binary"),
        "size_bytes": 18,
        "cargo_profile": "release",
        "compiled_profile_family": "release",
        "compiled_opt_level": "3",
        "strip": true,
        "profile_source": "Cargo.toml#profile.release",
        "build_command": "cargo build --bin pi --release"
    });
    std::fs::write(
        &control_path,
        serde_json::to_vec(&control).expect("serialize fixture control"),
    )
    .expect("write fixture control");
    control_path
}

#[test]
fn binary_size_budget_requires_hash_bound_release_control() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    write_binary_size_control_fixture(tmp.path(), false);

    let (actual, source) = read_binary_size(tmp.path());
    assert_eq!(actual, Some(18.0 / 1024.0 / 1024.0));
    assert!(source.contains("#control=release_binary_v1;"));
    assert!(source.contains("profile=release;opt_level=3;strip=true"));

    write_binary_size_control_fixture(tmp.path(), true);
    let (actual, source) = read_binary_size(tmp.path());
    assert_eq!(actual, None);
    assert!(source.contains("source_dirty must be false"));
    let failures = evaluate_release_measurement_controls(tmp.path());
    assert!(failures.iter().any(|failure| {
        failure.contract_id == "invalid_binary_size_measurement_control"
            && failure.budget_name.as_deref() == Some("binary_size_release")
    }));
}

#[test]
fn binary_size_candidate_builder_is_release_only() {
    let target_dir = Path::new("/tmp/pi-agent-target");
    let candidates = build_binary_size_candidate_paths(target_dir, None, "");
    assert_eq!(candidates, vec![target_dir.join("release/pi")]);
}

#[test]
fn binary_size_candidate_builder_prefers_override_then_release() {
    let target_dir = Path::new("/tmp/pi-agent-target");
    let override_path = target_dir.join("custom-release/pi");
    let candidates = build_binary_size_candidate_paths(target_dir, Some(override_path.clone()), "");
    assert_eq!(
        candidates,
        vec![override_path, target_dir.join("release/pi")]
    );
}

#[test]
fn binary_size_candidate_builder_never_falls_back_to_perf_or_profile_binaries() {
    // bd-sog97.2: measuring the perf-profile binary against the shipping
    // budget recorded 313.97MB while the stripped release artifact is ~34MiB.
    // No detected profile may introduce a non-release candidate.
    let target_dir = Path::new("/tmp/pi-agent-target");
    for profile in [
        "",
        "bench-profile",
        "debug",
        "DeBuG",
        "  DeBuG\t",
        "perf",
        "release",
        " \t ",
        " release ",
    ] {
        let candidates = build_binary_size_candidate_paths(target_dir, None, profile);
        assert_eq!(
            candidates,
            vec![target_dir.join("release/pi")],
            "profile={profile:?} must not add non-release candidates"
        );
    }
}

#[test]
fn binary_size_candidate_builder_dedups_override_matching_release() {
    let target_dir = Path::new("/tmp/pi-agent-target");
    let release = target_dir.join("release/pi");
    let candidates =
        build_binary_size_candidate_paths(target_dir, Some(release.clone()), "release");
    assert_eq!(candidates, vec![release]);
}

fn valid_context_intelligence_budget_artifact_fixture() -> Value {
    json!({
        "schema": CONTEXT_INTELLIGENCE_PERF_SCHEMA,
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "run_id": "context-budget-test",
        "correlation_id": "context-budget-test",
        "environment": {
            "cargo_target_dir": "/data/tmp/pi_agent_rust_cargo/test/target",
            "tmpdir": "/data/tmp/pi_agent_rust_cargo/test/tmp"
        },
        "host": {
            "os": "linux",
            "arch": "x86_64"
        },
        "workspace": {
            "fixture": "synthetic_large_workspace",
            "files": 128,
            "graph_nodes": 512,
            "graph_edges": 768
        },
        "cache_hit_miss": {
            "cold_graph_build": "miss:no_prior_graph",
            "warm_graph_build": "hit:fingerprint_stable",
            "incremental_update": "miss:input_fingerprint_changed"
        },
        "determinism": {
            "randomized_file_order_checked": true,
            "matched": true,
            "first_summary_sha256": "abc123",
            "second_summary_sha256": "abc123"
        },
        "metrics": {
            "context_graph_build_cold_ms": {"p95_ms": 42.0},
            "context_graph_build_warm_ms": {"p95_ms": 12.0},
            "context_incremental_update_ms": {"p95_ms": 18.0},
            "context_planning_ms": {"p95_ms": 3.0},
            "context_bundle_serialization_ms": {"p95_ms": 1.5},
            "context_bundle_estimated_bytes": {"bytes": 8192.0}
        }
    })
}

fn write_context_intelligence_budget_artifact(path: &Path, payload: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create context budget artifact dir");
    }
    std::fs::write(
        path,
        serde_json::to_string_pretty(payload).unwrap_or_default(),
    )
    .expect("write context intelligence budget artifact");
}

#[test]
fn context_intelligence_budget_reader_uses_criterion_latency_and_artifact_size() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let artifact = tmp
        .path()
        .join("target/perf/context_intelligence_planner_budget.json");
    write_context_intelligence_budget_artifact(
        &artifact,
        &valid_context_intelligence_budget_artifact_fixture(),
    );
    let criterion = tmp
        .path()
        .join("target/criterion/semantic_context/graph_build_cold/large_workspace/new/sample.json");
    write_context_intelligence_budget_artifact(
        &criterion,
        &serde_json::json!({
            "iters": [1.0, 1.0, 1.0, 1.0],
            "times": [10_000_000.0, 20_000_000.0, 30_000_000.0, 99_000_000.0]
        }),
    );

    let (actual, source) = read_context_intelligence_budget_metric(
        tmp.path(),
        "context_graph_build_cold_p95",
        Some("graph_build_cold"),
    );

    assert_eq!(actual, Some(99.0));
    assert_eq!(
        source,
        "cargo-target[0]://criterion/semantic_context/graph_build_cold/large_workspace/new/sample.json"
    );

    let (bundle_bytes, bundle_source) = read_context_intelligence_budget_metric(
        tmp.path(),
        "context_bundle_estimated_bytes_max",
        None,
    );
    assert_eq!(bundle_bytes, Some(8192.0));
    assert_eq!(
        bundle_source,
        "cargo-target[0]://perf/context_intelligence_planner_budget.json"
    );
}

#[test]
fn criterion_context_p95_rejects_malformed_or_non_positive_samples() {
    assert_eq!(
        criterion_sample_p95_ns(&json!({
            "iters": [1.0, 2.0, 4.0],
            "times": [10.0, 40.0, 60.0]
        })),
        Some(20.0)
    );
    for invalid in [
        json!({"iters": [], "times": []}),
        json!({"iters": [1.0], "times": []}),
        json!({"iters": [0.0], "times": [1.0]}),
        json!({"iters": [1.0], "times": [0.0]}),
    ] {
        assert_eq!(criterion_sample_p95_ns(&invalid), None);
    }
}

#[cfg(unix)]
#[test]
fn context_intelligence_budget_reader_rejects_stale_criterion_sample() {
    use std::time::{Duration, SystemTime};

    let tmp = tempfile::tempdir().expect("create tempdir");
    let sample = tmp
        .path()
        .join("target/criterion/semantic_context/graph_build_cold/large_workspace/new/sample.json");
    write_context_intelligence_budget_artifact(
        &sample,
        &json!({"iters": [1.0], "times": [10_000_000.0]}),
    );
    let file = std::fs::File::options()
        .write(true)
        .open(&sample)
        .expect("open Criterion sample for timestamp mutation");
    file.set_times(
        std::fs::FileTimes::new().set_modified(
            SystemTime::now()
                .checked_sub(Duration::from_hours(48))
                .expect("represent old Criterion timestamp"),
        ),
    )
    .expect("set stale Criterion timestamp");

    let (actual, source) = read_criterion_context_intelligence(tmp.path(), "graph_build_cold");
    assert_eq!(actual, None);
    assert!(
        source.contains("stale:"),
        "unexpected rejection source: {source}"
    );
}

#[test]
fn context_intelligence_budget_contract_accepts_valid_artifact() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let artifact = tmp
        .path()
        .join("target/perf/context_intelligence_planner_budget.json");
    write_context_intelligence_budget_artifact(
        &artifact,
        &valid_context_intelligence_budget_artifact_fixture(),
    );

    let failures = evaluate_context_intelligence_budget_contract(tmp.path(), 24.0);
    assert!(
        failures.is_empty(),
        "did not expect context intelligence budget failures, got: {failures:?}",
    );
}

#[test]
fn context_intelligence_budget_contract_rejects_missing_or_mismatched_run_id() {
    for replacement in [Value::Null, json!("foreign-run")] {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let artifact = tmp
            .path()
            .join("target/perf/context_intelligence_planner_budget.json");
        let mut payload = valid_context_intelligence_budget_artifact_fixture();
        payload["run_id"] = replacement;
        write_context_intelligence_budget_artifact(&artifact, &payload);

        let failures = evaluate_context_intelligence_budget_contract(tmp.path(), 24.0);
        assert!(
            failures.iter().any(|failure| {
                failure.contract_id == "invalid_post_generation_evidence_lineage"
                    && failure.detail.contains("run_id must equal correlation_id")
            }),
            "expected run lineage failure, got: {failures:?}",
        );
    }
}

#[test]
fn context_intelligence_budget_contract_fails_closed_when_missing() {
    let tmp = tempfile::tempdir().expect("create tempdir");

    let failures = evaluate_context_intelligence_budget_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "missing_or_stale_context_intelligence_budget_evidence"
        }),
        "expected missing context budget evidence failure, got: {failures:?}",
    );
}

#[test]
fn context_intelligence_budget_contract_requires_randomized_order_replay() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let artifact = tmp
        .path()
        .join("target/perf/context_intelligence_planner_budget.json");
    let mut payload = valid_context_intelligence_budget_artifact_fixture();
    payload["determinism"]["matched"] = json!(false);
    write_context_intelligence_budget_artifact(&artifact, &payload);

    let failures = evaluate_context_intelligence_budget_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "invalid_context_intelligence_determinism_contract"
        }),
        "expected determinism contract failure, got: {failures:?}",
    );
}

fn write_stratification_artifact(path: &Path, invalidity_reasons: &[&str], include_full_e2e: bool) {
    let full_e2e_layer = include_full_e2e.then(|| {
        json!({
            "layer_id": "full_e2e_long_session",
            "absolute_metrics": {"value": 120.0},
            "relative_metrics": {
                "rust_vs_node_ratio": 1.8,
                "rust_vs_node_ratio_basis": "matched_legacy_pi_mono_extension_loader",
                "rust_vs_bun_ratio": 1.5,
                "rust_vs_bun_ratio_basis": "matched_legacy_pi_mono_extension_loader"
            }
        })
    });
    write_stratification_artifact_with_full_e2e_layer(path, invalidity_reasons, full_e2e_layer);
}

fn write_stratification_artifact_with_full_e2e_layer(
    path: &Path,
    invalidity_reasons: &[&str],
    full_e2e_layer: Option<Value>,
) {
    let full_e2e_layers = full_e2e_layer.into_iter().collect::<Vec<_>>();
    write_stratification_artifact_with_claim_guard(
        path,
        invalidity_reasons,
        &full_e2e_layers,
        Some(true),
        Some(!full_e2e_layers.is_empty()),
    );
}

fn write_stratification_artifact_with_full_e2e_layers(
    path: &Path,
    invalidity_reasons: &[&str],
    full_e2e_layers: &[Value],
) {
    write_stratification_artifact_with_claim_guard(
        path,
        invalidity_reasons,
        full_e2e_layers,
        Some(true),
        Some(!full_e2e_layers.is_empty()),
    );
}

fn write_stratification_artifact_with_claim_guard(
    path: &Path,
    invalidity_reasons: &[&str],
    full_e2e_layers: &[Value],
    global_claim_valid: Option<bool>,
    full_e2e_layer_coverage: Option<bool>,
) {
    let mut full_e2e_layers = full_e2e_layers.to_vec();
    for layer in &mut full_e2e_layers {
        if let Some(layer_object) = layer.as_object_mut() {
            layer_object
                .entry("evidence_state".to_string())
                .or_insert_with(|| Value::String("measured".to_string()));
            layer_object
                .entry("confidence".to_string())
                .or_insert_with(|| Value::String("high".to_string()));
        }
        let Some(relative_metrics) = layer
            .get_mut("relative_metrics")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        for (ratio_field, basis_field) in [
            ("rust_vs_node_ratio", "rust_vs_node_ratio_basis"),
            ("rust_vs_bun_ratio", "rust_vs_bun_ratio_basis"),
        ] {
            if relative_metrics.contains_key(basis_field) {
                continue;
            }
            let basis = if relative_metrics.get(ratio_field) == Some(&Value::Null) {
                "missing"
            } else {
                "matched_legacy_pi_mono_extension_loader"
            };
            relative_metrics.insert(basis_field.to_string(), Value::String(basis.to_string()));
        }
    }
    let full_e2e_contract_matched = !full_e2e_layers.is_empty();
    let mut layers = vec![
        json!({
            "layer_id": "cold_load_init",
            "evidence_state": "measured",
            "confidence": "high",
            "absolute_metrics": {"value": 10.0},
            "relative_metrics": {
                "rust_vs_node_ratio": 2.1,
                "rust_vs_node_ratio_basis": "matched_legacy_pi_mono_extension_loader",
                "rust_vs_bun_ratio": 1.7,
                "rust_vs_bun_ratio_basis": "matched_legacy_pi_mono_extension_loader"
            }
        }),
        json!({
            "layer_id": "per_call_dispatch_micro",
            "evidence_state": "measured",
            "confidence": "high",
            "absolute_metrics": {"value": 40.0},
            "relative_metrics": {
                "rust_vs_node_ratio": 2.0,
                "rust_vs_node_ratio_basis": "matched_legacy_pi_mono_extension_loader",
                "rust_vs_bun_ratio": 1.6,
                "rust_vs_bun_ratio_basis": "matched_legacy_pi_mono_extension_loader"
            }
        }),
    ];
    if !full_e2e_layers.is_empty() {
        layers.extend(full_e2e_layers);
    }

    let mut cherry_pick_guard = serde_json::Map::new();
    cherry_pick_guard.insert(
        "invalidity_reasons".to_string(),
        Value::Array(
            invalidity_reasons
                .iter()
                .map(|reason| Value::String((*reason).to_string()))
                .collect(),
        ),
    );
    if let Some(valid) = global_claim_valid {
        cherry_pick_guard.insert("global_claim_valid".to_string(), Value::Bool(valid));
    }
    if let Some(covered) = full_e2e_layer_coverage {
        let mut layer_coverage = serde_json::Map::new();
        layer_coverage.insert("cold_load_init".to_string(), Value::Bool(true));
        layer_coverage.insert("per_call_dispatch_micro".to_string(), Value::Bool(true));
        layer_coverage.insert("full_e2e_long_session".to_string(), Value::Bool(covered));
        cherry_pick_guard.insert("layer_coverage".to_string(), Value::Object(layer_coverage));
    }

    let payload = json!({
        "schema": "pi.perf.extension_benchmark_stratification.v1",
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "layers": layers,
        "claim_integrity": {
            "cross_runtime_comparison": {
                "contract_schema": "pi.perf.cross_runtime_comparison.v1",
                "legacy_pi_mono_executed_required": true,
                "exact_workload_and_host_contract_required": true,
                "portable_shim_record_count": 0,
                "true_legacy_pi_mono_record_count": 10,
                "matched_layer_contracts": {
                    "cold_load_init": true,
                    "per_call_dispatch_micro": true,
                    "full_e2e_long_session": full_e2e_contract_matched
                }
            },
            "cherry_pick_guard": Value::Object(cherry_pick_guard)
        }
    });
    std::fs::write(
        path,
        serde_json::to_string_pretty(&payload).unwrap_or_default(),
    )
    .expect("write stratification artifact");
}

fn phase1_swarm_metrics_fixture(seed: f64) -> Value {
    json!({
        "latency_quantiles_ms": {
            "p50": seed,
            "p95": seed + 1.0,
            "p99": seed + 2.0,
            "p999": seed + 3.0
        },
        "queue_depth": {"p50": 1.0, "p95": 2.0, "p99": 3.0, "p999": 4.0, "max": 5.0},
        "resource_usage": {"rss_mb": 128.0, "cpu_pct": 50.0},
        "component_breakdown_ms": {"tool": 10.0, "provider": 20.0, "extension": 5.0, "session": 7.0},
        "stage_breakdown_ms": {"open": 48.0, "append": 36.0, "save": 22.0, "index": 11.0},
        "host_capacity": {"target_cpu_cores": 4.0, "observed_cpu_cores": 8.0, "mem_total_mb": 65_536.0}
    })
}

fn phase1_matrix_cell_fixture(partition: &str, session_messages: u64, seed: f64) -> Value {
    json!({
        "workload_partition": partition,
        "session_messages": session_messages,
        "scenario_id": format!("{partition}/session_{session_messages}"),
        "status": "pass",
        "missing_reasons": [],
        "stage_attribution": {
            "open_ms": 48.0,
            "append_ms": 36.0,
            "save_ms": 22.0,
            "index_ms": 11.0,
            "total_stage_ms": 117.0
        },
        "swarm_metrics": phase1_swarm_metrics_fixture(seed),
        "primary_e2e": {
            "wall_clock_ms": 120.0,
            "rust_vs_node_ratio": 0.8,
            "rust_vs_bun_ratio": 0.9
        },
        "lineage": {
            "evidence_class": "measured",
            "confidence": "high",
            "eligible_for_regression_gate": true,
            "measurement_method": "wall_clock_observation",
            "measurement_boundary": "production_session_stage_instrumentation",
            "measurement_contract_version": "production_session_stage_instrumentation.v1"
        }
    })
}

fn valid_weighted_bottleneck_attribution_fixture() -> Value {
    json!({
        "schema": "pi.perf.phase1_weighted_bottleneck_attribution.v1",
        "status": "computed",
        "weighting_policy": "session_messages",
        "confidence_method": "weighted_normal_approx_95",
        "per_scale": [
            {
                "session_messages": 100_000,
                "partitions": [
                    {
                        "workload_partition": "matched-state",
                        "present": true,
                        "scenario_id": "matched-state/session_100000",
                        "total_stage_ms": 117.0,
                        "stage_pct": {
                            "open_ms": 41.0,
                            "append_ms": 31.0,
                            "save_ms": 19.0,
                            "index_ms": 9.0
                        }
                    },
                    {
                        "workload_partition": "realistic",
                        "present": true,
                        "scenario_id": "realistic/session_100000",
                        "total_stage_ms": 105.0,
                        "stage_pct": {
                            "open_ms": 42.0,
                            "append_ms": 30.0,
                            "save_ms": 18.0,
                            "index_ms": 10.0
                        }
                    }
                ]
            }
        ],
        "global_ranking": [
            {
                "stage": "open_ms",
                "weighted_stage_ms": 9_200_000.0,
                "weighted_contribution_pct": 41.4,
                "mean_share_pct": 41.4,
                "ci95_lower_pct": 40.8,
                "ci95_upper_pct": 42.0,
                "sample_size": 10
            }
        ],
        "lineage": {
            "source_stream": "phase1_matrix_validation.matrix_cells",
            "source_cell_count": 10,
            "valid_cell_count": 10
        }
    })
}

fn write_phase1_matrix_validation_artifact(path: &Path, weighted_bottleneck_attribution: &Value) {
    let required_sizes = [100_000_u64, 200_000, 500_000, 1_000_000, 5_000_000];
    let matrix_cells = ["matched-state", "realistic"]
        .into_iter()
        .flat_map(|partition| {
            required_sizes
                .into_iter()
                .enumerate()
                .map(move |(index, size)| {
                    phase1_matrix_cell_fixture(partition, size, 10.0 + index as f64)
                })
        })
        .collect::<Vec<_>>();
    let payload = json!({
        "schema": "pi.perf.phase1_matrix_validation.v1",
        "run_id": "20260217T000000Z",
        "correlation_id": "abc123def456",
        "matrix_requirements": {
            "required_partition_tags": ["matched-state", "realistic"],
            "required_session_message_sizes": required_sizes,
            "required_cell_count": 10
        },
        "matrix_cells": matrix_cells,
        "regression_guards": {
            "memory": "pass",
            "correctness": "pass",
            "security": "pass",
            "failure_or_gap_reasons": []
        },
        "evidence_links": {
            "phase1_unit_and_fault_injection": {
                "fault_injection_manifest_path": "tests/e2e_results/persistence-fault-injection/run/run-manifest.json",
                "fault_injection_summary_path": "tests/e2e_results/persistence-fault-injection/run/integrity-summary.json",
                "fault_injection_manifest": {
                    "path": "tests/e2e_results/persistence-fault-injection/run/run-manifest.json",
                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "size_bytes": 1024
                },
                "fault_injection_summary": {
                    "path": "tests/e2e_results/persistence-fault-injection/run/integrity-summary.json",
                    "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "size_bytes": 2048
                }
            }
        },
        "stage_summary": {
            "required_evidence_contract": {
                "evidence_class": "measured",
                "confidence": "high",
                "eligible_for_regression_gate": true,
                "measurement_method": "wall_clock_observation",
                "measurement_boundary": "production_session_stage_instrumentation",
                "measurement_contract_version": "production_session_stage_instrumentation.v1"
            },
            "cells_with_complete_stage_breakdown": 10,
            "cells_missing_stage_breakdown": 0,
            "covered_cells": 10,
            "missing_cells": []
        },
        "swarm_summary": {
            "required_latency_quantiles": ["p50", "p95", "p99", "p999"],
            "required_queue_depth_quantiles": ["p50", "p95", "p99", "p999", "max"],
            "required_resource_usage_keys": ["rss_mb", "cpu_pct"],
            "required_component_breakdown_keys": ["tool", "provider", "extension", "session"],
            "required_stage_breakdown_keys": ["open", "append", "save", "index"],
            "cells_with_complete_swarm_metrics": 10,
            "cells_missing_swarm_metrics": 0,
            "missing_cells": []
        },
        "primary_outcomes": {
            "status": "pass",
            "wall_clock_ms": 120.0,
            "rust_vs_node_ratio": 0.8,
            "rust_vs_bun_ratio": 0.9,
            "missing_reasons": []
        },
        "consumption_contract": {
            "artifact_ready_for_phase5": true
        },
        "weighted_bottleneck_attribution": weighted_bottleneck_attribution
    });
    std::fs::write(
        path,
        serde_json::to_string_pretty(&payload).unwrap_or_default(),
    )
    .expect("write phase1 matrix artifact");
}

#[test]
fn required_e2e_ratio_contract_fails_when_full_e2e_evidence_missing() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    write_stratification_artifact(&artifact, &[], false);

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contract_id == "missing_required_e2e_or_ratio_outputs"),
        "expected missing_required_e2e_or_ratio_outputs failure, got: {failures:?}",
    );
}

#[test]
fn required_e2e_ratio_contract_flags_microbench_only_claim() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    write_stratification_artifact(&artifact, &["microbench_only_claim"], true);

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contract_id == "microbench_only_claim"),
        "expected microbench_only_claim failure, got: {failures:?}",
    );
}

#[test]
fn required_e2e_ratio_contract_fails_when_full_e2e_values_non_positive() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    let invalid_full_e2e = json!({
        "layer_id": "full_e2e_long_session",
        "absolute_metrics": {"value": 0.0},
        "relative_metrics": {"rust_vs_node_ratio": -1.0, "rust_vs_bun_ratio": 1.5}
    });
    write_stratification_artifact_with_full_e2e_layer(&artifact, &[], Some(invalid_full_e2e));

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contract_id == "missing_required_e2e_or_ratio_outputs"),
        "expected missing_required_e2e_or_ratio_outputs failure, got: {failures:?}",
    );
}

#[test]
fn required_e2e_ratio_contract_fails_when_full_e2e_values_non_numeric() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    let invalid_full_e2e = json!({
        "layer_id": "full_e2e_long_session",
        "absolute_metrics": {"value": "n/a"},
        "relative_metrics": {"rust_vs_node_ratio": 1.8, "rust_vs_bun_ratio": null}
    });
    write_stratification_artifact_with_full_e2e_layer(&artifact, &[], Some(invalid_full_e2e));

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contract_id == "missing_required_e2e_or_ratio_outputs"),
        "expected missing_required_e2e_or_ratio_outputs failure, got: {failures:?}",
    );
}

#[test]
fn required_e2e_ratio_contract_rejects_unmatched_comparator_basis() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    let invalid_full_e2e = json!({
        "layer_id": "full_e2e_long_session",
        "absolute_metrics": {"value": 120.0},
        "relative_metrics": {
            "rust_vs_node_ratio": 1.8,
            "rust_vs_node_ratio_basis": "node_legacy_extension_workloads",
            "rust_vs_bun_ratio": 1.5,
            "rust_vs_bun_ratio_basis": "matched_legacy_pi_mono_extension_loader"
        }
    });
    write_stratification_artifact_with_full_e2e_layer(&artifact, &[], Some(invalid_full_e2e));

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        failures
            .iter()
            .any(|failure| { failure.contract_id == "invalid_cross_runtime_comparison_contract" }),
        "expected invalid cross-runtime comparison failure, got: {failures:?}",
    );
}

#[test]
fn required_e2e_ratio_contract_rejects_inferred_release_evidence() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    let inferred_full_e2e = json!({
        "layer_id": "full_e2e_long_session",
        "evidence_state": "inferred",
        "confidence": "high",
        "absolute_metrics": {"value": 120.0},
        "relative_metrics": {
            "rust_vs_node_ratio": 1.8,
            "rust_vs_node_ratio_basis": "matched_legacy_pi_mono_extension_loader",
            "rust_vs_bun_ratio": 1.5,
            "rust_vs_bun_ratio_basis": "matched_legacy_pi_mono_extension_loader"
        }
    });
    write_stratification_artifact_with_full_e2e_layer(&artifact, &[], Some(inferred_full_e2e));

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        failures
            .iter()
            .any(|failure| { failure.contract_id == "invalid_cross_runtime_comparison_contract" }),
        "expected inferred release evidence failure, got: {failures:?}",
    );
}

#[test]
fn required_e2e_ratio_contract_fails_when_duplicate_full_e2e_layers_present() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    let duplicate_layers = vec![
        json!({
            "layer_id": "full_e2e_long_session",
            "absolute_metrics": {"value": 120.0},
            "relative_metrics": {"rust_vs_node_ratio": 1.8, "rust_vs_bun_ratio": 1.5}
        }),
        json!({
            "layer_id": "full_e2e_long_session",
            "absolute_metrics": {"value": 130.0},
            "relative_metrics": {"rust_vs_node_ratio": 1.7, "rust_vs_bun_ratio": 1.4}
        }),
    ];
    write_stratification_artifact_with_full_e2e_layers(&artifact, &[], &duplicate_layers);

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "missing_required_e2e_or_ratio_outputs"
                && failure
                    .detail
                    .contains("duplicate full_e2e_long_session layers")
        }),
        "expected duplicate full_e2e_long_session failure, got: {failures:?}",
    );
}

#[test]
fn required_e2e_ratio_contract_fails_when_global_claim_valid_is_false() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    let full_e2e_layers = vec![json!({
        "layer_id": "full_e2e_long_session",
        "absolute_metrics": {"value": 120.0},
        "relative_metrics": {"rust_vs_node_ratio": 1.8, "rust_vs_bun_ratio": 1.5}
    })];
    write_stratification_artifact_with_claim_guard(
        &artifact,
        &[],
        &full_e2e_layers,
        Some(false),
        Some(true),
    );

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "invalid_claim_integrity_guard"
                && failure.detail.contains("global_claim_valid=false")
        }),
        "expected invalid_claim_integrity_guard failure for false global_claim_valid, got: {failures:?}",
    );
}

#[test]
fn required_e2e_ratio_contract_fails_when_layer_coverage_missing() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    let full_e2e_layers = vec![json!({
        "layer_id": "full_e2e_long_session",
        "absolute_metrics": {"value": 120.0},
        "relative_metrics": {"rust_vs_node_ratio": 1.8, "rust_vs_bun_ratio": 1.5}
    })];
    write_stratification_artifact_with_claim_guard(
        &artifact,
        &[],
        &full_e2e_layers,
        Some(true),
        None,
    );

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "invalid_claim_integrity_guard"
                && failure.detail.contains("full_e2e_long_session\", None")
        }),
        "expected invalid_claim_integrity_guard failure for missing layer coverage, got: {failures:?}",
    );
}

#[test]
fn required_e2e_ratio_contract_fails_when_bun_killer_ratio_exceeds_threshold() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    let full_e2e_layer = json!({
        "layer_id": "full_e2e_long_session",
        "absolute_metrics": {"value": 120.0},
        "relative_metrics": {"rust_vs_node_ratio": 0.40, "rust_vs_bun_ratio": 0.34}
    });
    write_stratification_artifact_with_full_e2e_layer(&artifact, &[], Some(full_e2e_layer));

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contract_id == "bun_killer_ratio_release_gate"),
        "expected bun_killer_ratio_release_gate failure, got: {failures:?}",
    );
}

#[test]
fn required_e2e_ratio_contract_accepts_bun_killer_ratio_at_threshold() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf");
    std::fs::create_dir_all(&perf_dir).expect("create perf dir");
    let artifact = perf_dir.join("extension_benchmark_stratification.json");
    let full_e2e_layer = json!({
        "layer_id": "full_e2e_long_session",
        "absolute_metrics": {"value": 120.0},
        "relative_metrics": {"rust_vs_node_ratio": 0.30, "rust_vs_bun_ratio": 0.33}
    });
    write_stratification_artifact_with_full_e2e_layer(&artifact, &[], Some(full_e2e_layer));

    let failures = evaluate_required_e2e_ratio_contract(tmp.path(), 24.0);
    assert!(
        !failures
            .iter()
            .any(|failure| failure.contract_id == "bun_killer_ratio_release_gate"),
        "did not expect bun_killer_ratio_release_gate failure, got: {failures:?}",
    );
}

#[test]
fn phase1_weighted_contract_accepts_valid_artifact() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf/results");
    std::fs::create_dir_all(&perf_dir).expect("create perf results dir");
    let artifact = perf_dir.join("phase1_matrix_validation.json");
    write_phase1_matrix_validation_artifact(
        &artifact,
        &valid_weighted_bottleneck_attribution_fixture(),
    );

    let failures = evaluate_phase1_weighted_attribution_contract(tmp.path(), 24.0);
    assert!(
        failures.is_empty(),
        "did not expect weighted-attribution contract failures, got: {failures:?}",
    );
}

#[test]
fn phase1_weighted_contract_rejects_ready_artifact_with_unverified_guard() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf/results");
    std::fs::create_dir_all(&perf_dir).expect("create perf results dir");
    let artifact = perf_dir.join("phase1_matrix_validation.json");
    write_phase1_matrix_validation_artifact(
        &artifact,
        &valid_weighted_bottleneck_attribution_fixture(),
    );
    let mut payload: Value =
        serde_json::from_slice(&std::fs::read(&artifact).expect("read phase1 fixture"))
            .expect("parse phase1 fixture");
    payload["regression_guards"]["memory"] = json!("missing");
    std::fs::write(
        &artifact,
        serde_json::to_vec_pretty(&payload).expect("serialize mutated phase1 fixture"),
    )
    .expect("write mutated phase1 fixture");

    let failures = evaluate_phase1_weighted_attribution_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "phase1_matrix_not_ready_for_phase5"
                && failure.detail.contains("memory")
                && failure.detail.contains("missing")
        }),
        "ready=true must not override an unverified memory guard: {failures:?}"
    );
}

#[test]
fn phase1_weighted_contract_rejects_unbound_persistence_evidence() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf/results");
    std::fs::create_dir_all(&perf_dir).expect("create perf results dir");
    let artifact = perf_dir.join("phase1_matrix_validation.json");
    write_phase1_matrix_validation_artifact(
        &artifact,
        &valid_weighted_bottleneck_attribution_fixture(),
    );
    let mut payload: Value =
        serde_json::from_slice(&std::fs::read(&artifact).expect("read phase1 fixture"))
            .expect("parse phase1 fixture");
    payload["evidence_links"]["phase1_unit_and_fault_injection"]["fault_injection_summary"]["sha256"] =
        json!("not-a-digest");
    std::fs::write(
        &artifact,
        serde_json::to_vec_pretty(&payload).expect("serialize mutated phase1 fixture"),
    )
    .expect("write mutated phase1 fixture");

    let failures = evaluate_phase1_weighted_attribution_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "invalid_phase1_persistence_evidence_attestation"
                && failure.detail.contains("summary_attestation_valid=false")
        }),
        "unbound persistence bytes must not satisfy the Phase-5 consumer: {failures:?}"
    );
}

#[test]
fn phase1_weighted_contract_rejects_inferred_passing_cell_lineage() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf/results");
    std::fs::create_dir_all(&perf_dir).expect("create perf results dir");
    let artifact = perf_dir.join("phase1_matrix_validation.json");
    write_phase1_matrix_validation_artifact(
        &artifact,
        &valid_weighted_bottleneck_attribution_fixture(),
    );
    let mut payload: Value =
        serde_json::from_slice(&std::fs::read(&artifact).expect("read phase1 fixture"))
            .expect("parse phase1 fixture");
    payload["matrix_cells"][0]["lineage"]["evidence_class"] = json!("inferred");
    std::fs::write(
        &artifact,
        serde_json::to_vec_pretty(&payload).expect("serialize mutated phase1 fixture"),
    )
    .expect("write mutated phase1 fixture");

    let failures = evaluate_phase1_weighted_attribution_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "phase1_matrix_unmeasured_stage_evidence"
                && failure.detail.contains("invalid_pass_cell_indexes=[0]")
        }),
        "inferred pass-cell lineage must not satisfy the Phase-5 consumer: {failures:?}"
    );
}

#[test]
fn phase1_weighted_contract_rejects_ready_artifact_with_failed_matrix_cell() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf/results");
    std::fs::create_dir_all(&perf_dir).expect("create perf results dir");
    let artifact = perf_dir.join("phase1_matrix_validation.json");
    write_phase1_matrix_validation_artifact(
        &artifact,
        &valid_weighted_bottleneck_attribution_fixture(),
    );
    let mut payload: Value =
        serde_json::from_slice(&std::fs::read(&artifact).expect("read phase1 fixture"))
            .expect("parse phase1 fixture");
    payload["matrix_cells"][0]["status"] = json!("fail");
    std::fs::write(
        &artifact,
        serde_json::to_vec_pretty(&payload).expect("serialize mutated phase1 fixture"),
    )
    .expect("write mutated phase1 fixture");

    let failures = evaluate_phase1_weighted_attribution_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "invalid_phase1_matrix_validation_contract"
                && failure
                    .detail
                    .contains("not complete measured pass evidence")
        }),
        "artifact_ready_for_phase5=true must not override a failed matrix cell: {failures:?}"
    );
}

#[test]
fn phase1_weighted_contract_fails_when_object_missing() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf/results");
    std::fs::create_dir_all(&perf_dir).expect("create perf results dir");
    let artifact = perf_dir.join("phase1_matrix_validation.json");
    write_phase1_matrix_validation_artifact(&artifact, &Value::Null);

    let failures = evaluate_phase1_weighted_attribution_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "invalid_weighted_bottleneck_attribution_contract"
                && failure.detail.contains("must be an object")
        }),
        "expected missing weighted-attribution object failure, got: {failures:?}",
    );
}

#[test]
fn phase1_weighted_contract_fails_when_schema_invalid() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf/results");
    std::fs::create_dir_all(&perf_dir).expect("create perf results dir");
    let artifact = perf_dir.join("phase1_matrix_validation.json");
    let mut weighted = valid_weighted_bottleneck_attribution_fixture();
    weighted["schema"] = json!("pi.perf.phase1_weighted_bottleneck_attribution.v0");
    write_phase1_matrix_validation_artifact(&artifact, &weighted);

    let failures = evaluate_phase1_weighted_attribution_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "invalid_weighted_bottleneck_attribution_contract"
                && failure
                    .detail
                    .contains("schema must be pi.perf.phase1_weighted_bottleneck_attribution.v1")
        }),
        "expected invalid weighted schema failure, got: {failures:?}",
    );
}

#[test]
fn phase1_weighted_contract_fails_when_status_invalid() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf/results");
    std::fs::create_dir_all(&perf_dir).expect("create perf results dir");
    let artifact = perf_dir.join("phase1_matrix_validation.json");
    let mut weighted = valid_weighted_bottleneck_attribution_fixture();
    weighted["status"] = json!("partial");
    write_phase1_matrix_validation_artifact(&artifact, &weighted);

    let failures = evaluate_phase1_weighted_attribution_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "invalid_weighted_bottleneck_attribution_contract"
                && failure
                    .detail
                    .contains("status must be one of computed/missing")
        }),
        "expected invalid weighted status failure, got: {failures:?}",
    );
}

#[test]
fn phase1_weighted_contract_fails_when_missing_status_coherence_breaks() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let perf_dir = tmp.path().join("target/perf/results");
    std::fs::create_dir_all(&perf_dir).expect("create perf results dir");
    let artifact = perf_dir.join("phase1_matrix_validation.json");
    let mut weighted = valid_weighted_bottleneck_attribution_fixture();
    weighted["status"] = json!("missing");
    write_phase1_matrix_validation_artifact(&artifact, &weighted);

    let failures = evaluate_phase1_weighted_attribution_contract(tmp.path(), 24.0);
    assert!(
        failures.iter().any(|failure| {
            failure.contract_id == "invalid_weighted_bottleneck_attribution_contract"
                && failure.detail.contains("status=missing requires")
        }),
        "expected missing-status coherence failure, got: {failures:?}",
    );
}

#[test]
fn perf_sli_matrix_defines_evidence_adjudication_contract() {
    let perf = load_perf_sli_matrix();
    let contract = perf["evidence_adjudication_contract"]
        .as_object()
        .expect("evidence_adjudication_contract must be object");

    assert_eq!(
        contract.get("schema").and_then(Value::as_str),
        Some("pi.perf.evidence_adjudication_contract.v1"),
        "evidence_adjudication_contract.schema must be versioned"
    );

    let required_inputs: Vec<&str> = contract["required_input_artifacts"]
        .as_array()
        .expect("required_input_artifacts must be an array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for required in [
        "summary_json",
        "baseline_variance_confidence",
        "extension_benchmark_stratification",
        "phase1_matrix_validation",
        "claim_integrity_scenario_cells",
    ] {
        assert!(
            required_inputs.contains(&required),
            "required_input_artifacts must include {required}"
        );
    }

    let statuses: Vec<&str> = contract["allowed_verdict_statuses"]
        .as_array()
        .expect("allowed_verdict_statuses must be an array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for status in ["resolved", "conflict", "stale", "non_canonical"] {
        assert!(
            statuses.contains(&status),
            "allowed_verdict_statuses must include {status}"
        );
    }
}

#[test]
fn perf_sli_matrix_adjudication_contract_is_fail_closed() {
    let perf = load_perf_sli_matrix();
    let contract = &perf["evidence_adjudication_contract"];

    let reason_codes: Vec<&str> = contract["fail_closed_reason_codes"]
        .as_array()
        .expect("fail_closed_reason_codes must be an array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for reason in [
        "missing_input_artifact",
        "stale_input_artifact",
        "lineage_mismatch",
        "confidence_conflict_unresolved",
        "non_canonical_claim_source",
    ] {
        assert!(
            reason_codes.contains(&reason),
            "fail_closed_reason_codes must include {reason}"
        );
    }

    assert!(
        perf["ci_enforcement"]["fail_closed_conditions"]
            .as_array()
            .expect("ci_enforcement.fail_closed_conditions must be an array")
            .iter()
            .filter_map(Value::as_str)
            .any(|condition| condition == "unresolved_conflicting_claims"),
        "ci_enforcement.fail_closed_conditions must include unresolved_conflicting_claims"
    );
}

#[test]
fn artifact_age_hours_uses_embedded_generated_at_and_ignores_fresh_mtime() {
    let tmp = tempfile::tempdir().expect("temporary directory");
    let artifact_path = tmp.path().join("test_artifact.json");
    let stale_time = chrono::Utc::now() - chrono::TimeDelta::hours(48);
    let payload = json!({
        "schema": "pi.perf.test.v1",
        "generated_at": stale_time.to_rfc3339(),
        "source_commit": "1234567890abcdef1234567890abcdef12345678",
    });
    std::fs::write(
        &artifact_path,
        serde_json::to_string_pretty(&payload).unwrap(),
    )
    .expect("write stale json artifact");

    // File was just written, so filesystem mtime is fresh (0s old),
    // but embedded generated_at is 48 hours old.
    let age = artifact_age_hours(&artifact_path).expect("computed age");
    assert!(
        age >= 47.9 && age <= 48.5,
        "expected embedded age ~48h, got {age}"
    );

    let rejection = evaluate_artifact_contract(tmp.path(), &[artifact_path.clone()], 24.0);
    assert!(
        rejection.is_some(),
        "expected artifact contract failure due to stale embedded generated_at"
    );
    assert!(
        rejection.unwrap().contains("stale/invalid (>24.00h)"),
        "expected stale rejection message"
    );
}

#[test]
fn artifact_age_hours_uses_embedded_jsonl_timestamp_and_ignores_fresh_mtime() {
    let tmp = tempfile::tempdir().expect("temporary directory");
    let artifact_path = tmp.path().join("test_workload.jsonl");
    let stale_time = chrono::Utc::now() - chrono::TimeDelta::hours(72);
    let record = json!({
        "schema": "pi.perf.workload.v1",
        "timestamp": stale_time.to_rfc3339(),
        "source_commit": "1234567890abcdef1234567890abcdef12345678",
        "iterations": 2000,
    });
    std::fs::write(
        &artifact_path,
        format!("{}\n", serde_json::to_string(&record).unwrap()),
    )
    .expect("write stale jsonl artifact");

    // Fresh filesystem mtime, stale embedded timestamp
    let age = artifact_age_hours(&artifact_path).expect("computed age");
    assert!(
        age >= 71.9 && age <= 72.5,
        "expected embedded age ~72h, got {age}"
    );

    let rejection = evaluate_artifact_contract(tmp.path(), &[artifact_path.clone()], 24.0);
    assert!(
        rejection.is_some(),
        "expected artifact contract failure due to stale embedded jsonl timestamp"
    );
}

#[test]
fn artifact_age_hours_accepts_fresh_embedded_timestamp_with_old_mtime() {
    let tmp = tempfile::tempdir().expect("temporary directory");
    let artifact_path = tmp.path().join("test_fresh.json");
    let fresh_time = chrono::Utc::now();
    let payload = json!({
        "schema": "pi.perf.test.v1",
        "generated_at": fresh_time.to_rfc3339(),
        "source_commit": "1234567890abcdef1234567890abcdef12345678",
    });
    std::fs::write(
        &artifact_path,
        serde_json::to_string_pretty(&payload).unwrap(),
    )
    .expect("write fresh json artifact");

    let age = artifact_age_hours(&artifact_path).expect("computed age");
    assert!(age < 0.1, "expected fresh embedded age < 0.1h, got {age}");

    let rejection = evaluate_artifact_contract(tmp.path(), &[artifact_path], 24.0);
    assert!(
        rejection.is_none(),
        "expected fresh artifact to pass contract evaluation"
    );
}

/// The `PiJS` regression gate must refuse records shaped like the checked-in
/// synthetic artifact (`bd-tool-call-throughput-canonical-o3ubk`).
///
/// Why this exists, since a test that asserts a rejection is easy to write for
/// the wrong reason. `tests/perf/reports/pijs_workload_perf.jsonl` holds 20,000
/// records that all carry `"binary_profile": "synthetic_stub"` and
/// `"source_dirty": true`, and the two tool-call budgets report
/// `missing_measurement_data` because the harness never looks in that
/// directory. The tempting fix is to point the harness at the file or to relax
/// the eligibility filter, and either would turn a fail-closed gate green on
/// the strength of a stub: those records would claim a mean tool-call latency of
/// 0.203 us against a 200 us budget and 697,643 calls/sec against a 5,000
/// minimum.
///
/// So the gate's refusal is the behaviour under test, not the bug. These two
/// cases pin it at the exact failure messages, so relaxing the filter to make
/// the budgets pass breaks them loudly.
#[test]
fn pijs_gate_refuses_synthetic_stub_records() {
    // Exactly the field set of the checked-in artifact: ten keys, no
    // eligibility flag, no lane size, no build provenance.
    let stub = |tool_name: &str, latency_us: f64, throughput: f64| {
        json!({
            "embedded_timestamp": "2026-08-28T09:17:30.813786+00:00",
            "source_commit": "e178a73d4145c25f09c845e65a8385a3684d7920",
            "source_dirty": true,
            "run_id": "pijs-20260828T091730Z",
            "correlation_id": "pijs-20260828T091730Z",
            "iteration": 0,
            "tool_name": tool_name,
            "latency_us": latency_us,
            "throughput_calls_per_sec": throughput,
            "binary_profile": "synthetic_stub",
        })
    };
    let events = vec![
        stub("read", 1.083, 236_451.022),
        stub("bash", 0.125, 4_991.0),
    ];

    let error = validate_pijs_gate_pair(&events, max_artifact_age_hours())
        .expect_err("synthetic stub records must not satisfy the PiJS regression gate");
    assert!(
        error.contains("requires exactly two eligible records"),
        "rejection must name the eligibility requirement, got: {error}"
    );
    assert!(
        error.contains("observed 0"),
        "no stub record carries eligible_for_regression_gate, so none is admitted; got: {error}"
    );
}

/// Marking stub records eligible is still not enough (bd-tool-call-throughput-canonical-o3ubk).
///
/// The companion to the case above, and the one that matters more: someone
/// looking at that failure could reasonably conclude the producer just forgot a
/// flag. It did not. The gate cross-checks the 1-call and 10-call lanes on
/// `binary_path`, `binary_sha256`, `build_fingerprint_contract`, `config_hash`,
/// `compiled_profile_family`, `compiled_opt_level`, `compiled_debug`,
/// `allocator_requested` and `allocator_effective`, and derives its metrics from
/// `total_calls` / `elapsed_us` / `per_call_us` rather than trusting a reported
/// latency. The synthetic records carry none of that, so adding the flag moves
/// the failure rather than fixing it.
#[test]
fn pijs_gate_refuses_stub_records_even_when_marked_eligible() {
    let stub = |tool_calls: u64| {
        json!({
            "embedded_timestamp": "2026-08-28T09:17:30.813786+00:00",
            "source_commit": "e178a73d4145c25f09c845e65a8385a3684d7920",
            "source_dirty": true,
            "run_id": "pijs-20260828T091730Z",
            "correlation_id": "pijs-20260828T091730Z",
            "iteration": 0,
            "tool_name": "read",
            "latency_us": 1.083,
            "throughput_calls_per_sec": 236_451.022,
            "binary_profile": "synthetic_stub",
            "eligible_for_regression_gate": true,
            "tool_calls_per_iteration": tool_calls,
        })
    };
    let events = vec![stub(1), stub(10)];

    let error = validate_pijs_gate_pair(&events, max_artifact_age_hours())
        .expect_err("an eligibility flag must not admit records with no build provenance");
    assert!(
        !error.contains("observed 0"),
        "the flag should get these records as far as per-record validation; got: {error}"
    );
}

#[test]
fn clean_overlay_receipt_accepts_optional_tree_oid_and_rejects_malformed_suffix() {
    let commit = "2b01c39756c5e247c657f93d88d49879bf9673a9";
    let fingerprint = "fe0d5151031be8fda7951fe7fe1f42f7ce344018fdb3ed21e6ada866b230b195";
    let tree = "303614b7f090b314059b50818d370b7be4a0477f";

    let legacy =
        format!("[RCH] clean-overlay receipt: base={commit} overlay-fingerprint={fingerprint}");
    let with_tree = format!("{legacy} tree={tree}");
    assert!(is_valid_clean_overlay_receipt(&legacy, commit, fingerprint));
    assert!(is_valid_clean_overlay_receipt(
        &with_tree,
        commit,
        fingerprint
    ));

    // Malformed, uppercase, short, wrong-commit, or extra-token receipts fail closed.
    assert!(!is_valid_clean_overlay_receipt(
        &format!("{legacy} tree=not-a-tree"),
        commit,
        fingerprint
    ));
    assert!(!is_valid_clean_overlay_receipt(
        &format!("{legacy} tree={}", tree.to_ascii_uppercase()),
        commit,
        fingerprint
    ));
    assert!(!is_valid_clean_overlay_receipt(
        &format!("{with_tree} extra=1"),
        commit,
        fingerprint
    ));
    assert!(!is_valid_clean_overlay_receipt(
        &with_tree,
        "0000000000000000000000000000000000000000",
        fingerprint
    ));
}
