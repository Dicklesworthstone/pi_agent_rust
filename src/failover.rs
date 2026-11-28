//! Cross-model failover machinery (bd-cv653.3.2).
//!
//! When a provider throws a classified transient failure (429/quota/overload
//! after the same-provider retry budget), the next entry of the configured
//! fallback chain continues the turn; the primary is restored after a
//! cooldown. Round-robin credentials rotate multiple keys per provider with
//! session affinity and per-credential backoff. Path-scoped model sets pin
//! model lists per repository root.
//!
//! Classification is deliberately conservative: authentication failures
//! (401/403/invalid key) NEVER trigger failover — they are loud user errors,
//! not provider capacity problems.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) mod provider_code;

/// Collect provider attempts into one externally visible logical turn.
///
/// Native attempts publish `AgentEnd` after their session save, but recovery
/// may continue through more attempts. Hosts must finish this state only
/// after observing the final durable outcome and closing recovery events.
/// Message and tool events continue streaming while their terminal payload
/// is retained across successful retries and provider transitions.
#[derive(Default)]
pub struct LogicalTurnEventState {
    session_id: Option<Arc<str>>,
    messages: Vec<crate::model::Message>,
    finished: bool,
}

impl LogicalTurnEventState {
    /// Forward the first start and ordinary events, retaining attempt ends.
    /// A finished or abandoned turn rejects every late callback.
    pub fn observe(&mut self, event: crate::agent::AgentEvent) -> Option<crate::agent::AgentEvent> {
        use crate::agent::AgentEvent;

        if self.finished {
            return None;
        }
        match event {
            AgentEvent::AgentEnd { messages, .. } => {
                self.messages.extend(messages);
                None
            }
            AgentEvent::AgentStart { session_id } => {
                if self.session_id.is_some() {
                    None
                } else {
                    self.session_id = Some(Arc::clone(&session_id));
                    Some(AgentEvent::AgentStart { session_id })
                }
            }
            event @ AgentEvent::AutoCompactionEnd {
                aborted: false,
                will_retry: true,
                error_message: None,
                ..
            } => {
                self.restored_tail();
                Some(event)
            }
            event => Some(event),
        }
    }

    /// Reflect a successfully persisted rewind. Calling this when a retry is
    /// merely announced would hide failed output after a rejected restoration.
    pub fn restored_tail(&mut self) {
        use crate::model::{Message, StopReason};

        // The agent emits accepted steering after a failed response, while
        // persistence places that response last so it can be rewound without
        // losing the steering. Mirror that rewind in the buffered event log
        // without reordering streamed events or discarding accepted input.
        let mut index = self.messages.len();
        while index > 0 {
            index -= 1;
            match &self.messages[index] {
                Message::User(_) | Message::Custom(_) => {}
                Message::Assistant(assistant)
                    if matches!(
                        assistant.stop_reason,
                        StopReason::Error | StopReason::Aborted
                    ) =>
                {
                    self.messages.remove(index);
                }
                // Completed responses and tool results are retained work,
                // never part of an incomplete response being rewound.
                Message::Assistant(_) | Message::ToolResult(_) => break,
            }
        }
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.finished
    }

    /// Emit at most one end, using the logical request's final error rather
    /// than an earlier provider attempt's result. No start means no synthetic
    /// lifecycle; a host can still report its pre-admission refusal separately.
    pub fn finish(&mut self, error: Option<String>) -> Option<crate::agent::AgentEvent> {
        if self.finished {
            return None;
        }
        self.finished = true;
        self.session_id
            .take()
            .map(|session_id| crate::agent::AgentEvent::AgentEnd {
                session_id,
                messages: std::mem::take(&mut self.messages),
                error,
            })
    }

    /// Seal an unobserved outcome without fabricating a durability receipt.
    /// Returns whether the caller abandoned an unfinished turn.
    pub fn abandon(&mut self) -> bool {
        if self.finished {
            return false;
        }
        self.finished = true;
        self.session_id = None;
        self.messages.clear();
        true
    }
}

/// Pair recovery events independently of the counters used to admit attempts.
/// A new retry or fallback closes the preceding unsuccessful attempt before
/// announcing its successor. Resetting a provider's retry budget cannot lose
/// an open lifecycle, and duplicate terminal events cannot close it twice.
#[derive(Default)]
pub(crate) struct RecoveryEventLifecycle {
    retry: Option<u32>,
    fallback: Option<(String, String)>,
}

impl RecoveryEventLifecycle {
    fn end_retry(
        &mut self,
        success: bool,
        error: Option<String>,
    ) -> Option<crate::agent::AgentEvent> {
        self.retry
            .take()
            .map(|attempt| crate::agent::AgentEvent::AutoRetryEnd {
                success,
                attempt,
                final_error: error,
            })
    }

    fn end_fallback(&mut self, success: bool) -> Option<crate::agent::AgentEvent> {
        self.fallback
            .take()
            .map(|(provider, model)| crate::agent::AgentEvent::FailoverEnd {
                success,
                provider,
                model,
                restored_primary: false,
            })
    }

    /// At most two closers precede the input event. Non-recovery events pass
    /// through unchanged; the execution surface still owns AgentStart/End.
    pub(crate) fn observe(
        &mut self,
        mut event: crate::agent::AgentEvent,
    ) -> [Option<crate::agent::AgentEvent>; 3] {
        use crate::agent::AgentEvent;

        let mut retry_end = None;
        let mut fallback_end = None;
        let forward = match &mut event {
            AgentEvent::AutoRetryStart {
                attempt,
                error_message,
                ..
            } => {
                retry_end = self.end_retry(false, Some(error_message.clone()));
                self.retry = Some(*attempt);
                true
            }
            AgentEvent::AutoRetryEnd { attempt, .. } => {
                let matches = self.retry == Some(*attempt);
                if matches {
                    self.retry = None;
                }
                matches
            }
            AgentEvent::FailoverStart {
                to_provider,
                to_model,
                ..
            } => {
                retry_end = self.end_retry(false, Some("Retry budget exhausted".to_string()));
                fallback_end = self.end_fallback(false);
                self.fallback = Some((to_provider.clone(), to_model.clone()));
                true
            }
            AgentEvent::FailoverEnd {
                provider,
                model,
                restored_primary: false,
                ..
            } => self.fallback.take().is_some_and(|target| {
                // The matching Start owns this identity even if a later
                // runtime transition changed the currently installed model.
                (*provider, *model) = target;
                true
            }),
            _ => true,
        };
        [retry_end, fallback_end, forward.then_some(event)]
    }

    pub(crate) fn finish(
        &mut self,
        success: bool,
        error: Option<String>,
    ) -> [Option<crate::agent::AgentEvent>; 2] {
        [self.end_retry(success, error), self.end_fallback(success)]
    }
}

/// A shared recovery-event sink for drivers with separate provider-attempt
/// callbacks. Keep one sink for the whole logical request, including every
/// provider hop, and finish it with the request's actual terminal outcome.
pub struct RecoveryEventStream {
    lifecycle: Mutex<RecoveryEventLifecycle>,
    output: Arc<dyn Fn(crate::agent::AgentEvent) + Send + Sync>,
}

impl RecoveryEventStream {
    #[must_use]
    pub fn new(output: impl Fn(crate::agent::AgentEvent) + Send + Sync + 'static) -> Self {
        Self {
            lifecycle: Mutex::new(RecoveryEventLifecycle::default()),
            output: Arc::new(output),
        }
    }

    pub fn emit(&self, event: crate::agent::AgentEvent) {
        let events = self
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .observe(event);
        // The callback may inspect the driver or emit another event. It must
        // never run while the lifecycle mutex is held.
        for event in events.into_iter().flatten() {
            (self.output)(event);
        }
    }

    pub fn finish(&self, success: bool, error: Option<String>) {
        let events = self
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finish(success, error);
        for event in events.into_iter().flatten() {
            (self.output)(event);
        }
    }
}

/// Failure classes relevant to failover decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverClass {
    /// Rate limit / quota exhaustion (429, insufficient_quota, …).
    Quota,
    /// Provider overloaded / capacity (529, service_unavailable, overloaded).
    Overload,
    /// Other transient failures after the retry budget is spent.
    Transient,
}

/// Which eligible provider failures may switch to a fallback model.
/// Same-provider retries keep their own classification and budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FallbackOn {
    #[default]
    Any,
    UsageLimit,
    ExceptUsageLimit,
}

impl FallbackOn {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::UsageLimit => "usage-limit",
            Self::ExceptUsageLimit => "except-usage-limit",
        }
    }

    /// Filter an already eligible provider failure. This never makes an
    /// authentication, context, or durability failure eligible for recovery.
    #[must_use]
    pub fn allows(self, error_text: &str) -> bool {
        match self {
            Self::Any => true,
            Self::UsageLimit => is_usage_limit(error_text),
            Self::ExceptUsageLimit => !is_usage_limit(error_text),
        }
    }
}

/// Account or subscription exhaustion, distinct from short rate/concurrency
/// throttles. A bare 402/429 carries no finer evidence; explicit throttle
/// wording takes precedence over ambiguous quota language.
fn is_usage_limit(error_text: &str) -> bool {
    let lower = error_text.to_ascii_lowercase();
    let status = recovery_http_status(&lower);
    // Google quota ids name their window (`GenerateRequestsPerMinutePer...`)
    // while the message says "quota exceeded" either way. A daily quota in
    // the same body is real exhaustion.
    let windowed_quota =
        (lower.contains("perminute") || lower.contains("persecond")) && !lower.contains("perday");
    if status != Some(402)
        && ([
            "per minute",
            "per-minute",
            "per second",
            "per-second",
            "requests/min",
            "tokens/min",
            "concurrent",
            "concurrency",
            "throttling.allocationquota",
        ]
        .iter()
        .any(|pattern| lower.contains(pattern))
            || lower
                .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .any(|token| matches!(token, "rpm" | "tpm" | "rps" | "tps"))
            || windowed_quota)
    {
        return false;
    }
    if is_quota_exhaustion(&lower)
        || [
            "usage_limit",
            "usage limit",
            "daily limit",
            "weekly limit",
            "monthly limit",
            "daily quota",
            "weekly quota",
            "monthly quota",
            "subscription limit",
        ]
        .iter()
        .any(|pattern| lower.contains(pattern))
    {
        return true;
    }
    if !matches!(status, Some(402 | 429)) {
        return false;
    }
    let headline = lower
        .strip_prefix("provider error: ")
        .map_or(lower.as_str(), |rest| {
            rest.split_once(": ").map_or(rest, |(_, message)| message)
        });
    // Providers wrap the body as `<Vendor> API error (HTTP 429): <body>`.
    // The vendor names the provider, not the failure; only the body counts.
    let headline = headline
        .split_once("api error (")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map_or(headline, |(_, body)| body);
    headline
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|token| !token.is_empty())
        .all(|token| {
            matches!(
                token,
                "api"
                    | "http"
                    | "https"
                    | "status"
                    | "error"
                    | "code"
                    | "response"
                    | "message"
                    | "no"
                    | "body"
                    | "402"
                    | "429"
            )
        })
}

/// Recognize response status evidence, never a numeric substring in an id.
/// A leading status belongs to the response even when the body quotes another
/// HTTP code. The diagnostic parser handles the normal HTTP/status wrappers.
fn recovery_http_status(lower: &str) -> Option<u16> {
    let mut headline = lower.trim();
    if let Some(rest) = headline.strip_prefix("provider error: ") {
        headline = rest.split_once(": ").map_or(rest, |(_, message)| message);
    }
    if let Some(rest) = headline
        .strip_prefix("io error:")
        .or_else(|| headline.strip_prefix("api error:"))
        .or_else(|| headline.strip_prefix("error:"))
    {
        headline = rest.trim_start();
    }
    if let Some(status) = leading_http_status(headline) {
        return Some(status);
    }
    if let Some(status) =
        crate::error::ProviderErrorSummary::from_error_text(None, lower).http_status
    {
        return Some(status);
    }
    // Providers also use `Name API error (503): ...` and JSON status fields.
    if let Some((_, rest)) = headline.split_once("api error (")
        && let Some(status) = leading_http_status(rest)
    {
        return Some(status);
    }
    for key in ["\"status\"", "\"status_code\"", "\"statuscode\""] {
        for (index, _) in lower.match_indices(key) {
            let rest = lower[index + key.len()..].trim_start();
            if let Some(value) = rest.strip_prefix(':') {
                let value = value.trim_start();
                let value = value.strip_prefix('"').unwrap_or(value);
                if let Some(status) = leading_http_status(value) {
                    return Some(status);
                }
            }
        }
    }
    None
}

fn leading_http_status(text: &str) -> Option<u16> {
    let digits = text.get(..3)?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit())
        || text[3..].starts_with(|ch: char| ch.is_alphanumeric() || ch == '_')
    {
        return None;
    }
    digits
        .parse::<u16>()
        .ok()
        .filter(|status| (100..=599).contains(status))
}

/// Some providers report exhausted credits as a 400/402 instead of a 429.
/// These specific capacity errors may change providers, but a generic mention
/// of billing/quota in an invalid request must not override its response status.
fn is_quota_exhaustion(lower: &str) -> bool {
    [
        "insufficient_quota",
        "quota exceeded",
        "quota_exceeded",
        "quota has been exceeded",
        "quota exhausted",
        "quota_exhausted",
        "quota will reset",
        "exhausted your capacity",
        "billing hard limit",
        "billing_not_active",
        "not enough credits",
        "credit balance is too low",
        "spending limit",
        "spending cap",
        "usage_limit_reached",
        "usage limit reached",
        "usage limit exceeded",
        "insufficient credits",
        "credits exhausted",
        "out of credits",
        "prepaid balance is used up",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
}

fn response_refuses_retry(lower: &str) -> bool {
    if let Some(class) = provider_code::connect_recovery(lower) {
        return class.is_none();
    }
    recovery_http_status(lower)
        .is_some_and(|status| (400..=499).contains(&status) && !matches!(status, 408 | 429))
}

/// Text-only recovery after the caller has ruled out authentication and
/// durability failures. Keep the old prose matcher, but do not feed it numeric
/// request ids, durations or token counts as if they were HTTP status codes.
fn provider_text_is_retryable(
    error_text: &str,
    usage_input_tokens: Option<u64>,
    context_window: Option<u32>,
) -> bool {
    if marks_credential_pool_exhausted(error_text)
        || crate::error::is_context_overflow(error_text, usage_input_tokens, context_window)
    {
        return false;
    }
    if let Some(class) = provider_code::connect_recovery(error_text) {
        return class.is_some();
    }
    let lower = error_text.to_ascii_lowercase();
    if let Some(status) = recovery_http_status(&lower)
        && (400..=599).contains(&status)
    {
        return matches!(status, 408 | 429 | 500..=599);
    }
    let prose: String = lower
        .chars()
        .map(|ch| if ch.is_ascii_digit() { '#' } else { ch })
        .collect();
    lower.contains("timed out")
        || lower.contains("timeout")
        || crate::error::is_retryable_error(&prose, usage_input_tokens, context_window)
}

/// Refusal shared by same-provider retry and failover. The input is lowercase.
/// Authentication wins even when the provider also mentions a transient status.
fn is_auth_failure(lower: &str) -> bool {
    const AUTH_PATTERNS: &[&str] = &[
        "unauthorized",
        "unauthenticated",
        "forbidden",
        "invalid api key",
        "invalid_api_key",
        "incorrect api key",
        "authentication failed",
        "authentication error",
        "authentication_error",
        "permission denied",
        "permission_denied",
        "expired token",
        "invalid token",
        "invalid_token",
        "invalid credentials",
        "invalid_credentials",
        "missing api key",
    ];
    if AUTH_PATTERNS.iter().any(|pattern| lower.contains(pattern)) {
        return true;
    }

    // The response status outranks unrelated numbers inside its body. Use the
    // same evidence for authentication and capacity classification, including
    // bare leading statuses and JSON wire spellings. Credential wording above
    // still wins over an outer transient status.
    if let Some(status) = recovery_http_status(lower) {
        return matches!(status, 401 | 403);
    }

    // Some providers emit a bare status instead. Match a complete token, never
    // the middle of a request id, a token count, or a duration such as 1403ms.
    lower
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .any(|token| matches!(token, "401" | "403"))
}

/// Classify an error text for failover. `None` = never fail over (auth and
/// other loud errors). Terminal markers and auth are checked before transient
/// patterns so a "401 ... quota" message never fails over.
pub fn classify_failover(error_text: &str) -> Option<FailoverClass> {
    const QUOTA_PATTERNS: &[&str] = &[
        "rate limit",
        "rate_limit",
        "too many requests",
        "quota",
        "insufficient_quota",
        "billing",
        "spending limit",
    ];
    const OVERLOAD_PATTERNS: &[&str] = &[
        "overloaded",
        "service unavailable",
        "service_unavailable",
        "capacity",
        "temporarily unavailable",
        "server error",
        "internal error",
    ];

    // Durability failures may follow completed side effects. Context overflow
    // needs compaction, not a replay against another provider.
    if marks_session_persistence(error_text)
        || crate::error::is_context_overflow(error_text, None, None)
    {
        return None;
    }
    let text = error_text.to_ascii_lowercase();

    // Auth: loud, user-actionable, never a failover trigger.
    if is_auth_failure(&text) {
        return None;
    }
    // A validated Connect code is the response classification, not an HTTP
    // status inferred from its explanation. Refusals above still win.
    if let Some(class) = provider_code::connect_recovery(error_text) {
        return class;
    }
    // Broad usage-limit labels can describe invalid request fields. Only
    // concrete exhaustion evidence may override a permanent client response.
    let status = recovery_http_status(&text);
    let usage_label_is_eligible = status
        .is_none_or(|status| !(400..=499).contains(&status) || matches!(status, 402 | 408 | 429));
    if is_quota_exhaustion(&text) || (usage_label_is_eligible && is_usage_limit(&text)) {
        return Some(FailoverClass::Quota);
    }
    if let Some(status) = status {
        match status {
            408 | 504 => return Some(FailoverClass::Transient),
            429 => return Some(FailoverClass::Quota),
            500..=599 => return Some(FailoverClass::Overload),
            // An invalid request cannot be repaired by another provider call,
            // even when its body quotes a transient status or retry wording.
            400..=499 => return None,
            _ => {}
        }
    }

    if QUOTA_PATTERNS.iter().any(|p| text.contains(p)) {
        return Some(FailoverClass::Quota);
    }

    if OVERLOAD_PATTERNS.iter().any(|p| text.contains(p)) {
        return Some(FailoverClass::Overload);
    }

    if provider_text_is_retryable(&text, None, None) {
        return Some(FailoverClass::Transient);
    }
    None
}

/// One resolved chain: the specs the controller walks on failure.
#[derive(Debug, Clone)]
pub struct FailoverChain {
    /// Ordered `provider/model[:thinking]` specs after the primary.
    pub entries: Vec<String>,
}

/// The host's recovery policy captured when native child work is admitted.
/// Role ownership is explicit provenance, never inferred from a model ID.
/// The wire representation contains routing settings only, never credentials.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildFallbackPolicy {
    role: String,
    retry: crate::config::RetrySettings,
    disabled_providers: Vec<String>,
}

impl ChildFallbackPolicy {
    /// Freeze both host and task workspace exclusions before isolation changes
    /// the child's cwd. An absent map is frozen as an empty map as well.
    #[must_use]
    pub fn capture(
        config: &crate::config::Config,
        role: crate::models::ModelRole,
        directories: &[&std::path::Path],
    ) -> Self {
        let mut retry = config.retry.clone().unwrap_or_default();
        retry.fallback_chains.get_or_insert_with(HashMap::new);
        let mut disabled_providers = config.disabled_providers.clone().unwrap_or_default();
        if let Some(overrides) = config.model_scope_overrides.as_deref() {
            for directory in directories {
                if let Some(scope) = best_scope_override(overrides, directory)
                    && let Some(disabled) = scope.disabled_providers.as_ref()
                {
                    disabled_providers.extend(disabled.iter().cloned());
                }
            }
        }
        disabled_providers.sort();
        disabled_providers.dedup();
        Self {
            role: role.as_str().to_string(),
            retry,
            disabled_providers,
        }
    }

    /// Validate and bound the hidden process argument before publishing work.
    pub fn to_cli_arg(&self) -> Result<String, String> {
        let encoded = serde_json::to_string(self)
            .map_err(|_| "could not encode child fallback policy".to_string())?;
        if encoded.len() > 32 * 1024 {
            return Err("child fallback policy exceeds 32 KiB".to_string());
        }
        Ok(encoded)
    }

    /// Startup recovery drivers use this same snapshot for their retry gates,
    /// cooldowns and budgets even when the child has a different working tree.
    pub fn apply_to_config(&self, config: &mut crate::config::Config) {
        config.retry = Some(self.retry.clone());
        let disabled = config.disabled_providers.get_or_insert_with(Vec::new);
        disabled.extend(self.disabled_providers.iter().cloned());
        disabled.sort();
        disabled.dedup();
    }

    #[must_use]
    pub fn allows_provider(&self, provider: &str) -> bool {
        !provider_is_disabled(&self.disabled_providers, None, provider)
    }

    /// An explicit user selection retires role ownership while retaining the
    /// admitted host policy and provider exclusions for this child lifetime.
    pub(crate) fn use_default_role(&mut self) {
        self.role = "default".to_string();
    }

    #[must_use]
    pub fn chain(
        &self,
        provider: &str,
        model_id: &str,
        models: &[crate::models::ModelEntry],
    ) -> Option<FailoverChain> {
        if self.retry.enabled == Some(false) || self.retry.model_fallback == Some(false) {
            return None;
        }
        let chains = self.retry.fallback_chains.as_ref()?;
        // A missing role inherits default; an explicitly empty role owns the
        // decision and disables fallback, including exact-model chains.
        let role = if chains.contains_key(&self.role) {
            self.role.as_str()
        } else {
            "default"
        };
        chain_for(chains, role, provider, model_id, models)
    }
}

impl std::str::FromStr for ChildFallbackPolicy {
    type Err = String;

    fn from_str(encoded: &str) -> Result<Self, Self::Err> {
        if encoded.len() > 32 * 1024 {
            return Err("child fallback policy exceeds 32 KiB".to_string());
        }
        let policy: Self = serde_json::from_str(encoded)
            .map_err(|_| "invalid child fallback policy".to_string())?;
        if crate::models::ModelRole::from_name(&policy.role)
            .is_none_or(|role| role.as_str() != policy.role)
            || policy.retry.fallback_chains.is_none()
        {
            return Err("invalid child fallback role or chain map".to_string());
        }
        Ok(policy)
    }
}

/// Resolve the chain for a role name or an exact `provider/model` spec.
///
/// Looks up fallback chains from `retry.fallbackChains`. Role keys take precedence
/// over exact model specs. Provider aliases and surrounding spec whitespace follow
/// model resolution in the full catalog, before credential filtering. Separately
/// declared providers cannot borrow each other's policy through a built-in alias.
/// An exact key wins over equivalent spellings; otherwise the lexicographically
/// first matching key wins, independent of `HashMap` iteration order.
/// An explicitly empty chain owns its key and disables further fallback.
pub fn chain_for<S: std::hash::BuildHasher>(
    chains: &HashMap<String, Vec<String>, S>,
    role: &str,
    provider: &str,
    model_id: &str,
    models: &[crate::models::ModelEntry],
) -> Option<FailoverChain> {
    if let Some(entries) = chains.get(role) {
        return Some(FailoverChain {
            entries: entries.clone(),
        });
    }
    let full = format!("{provider}/{model_id}");
    if let Some(entries) = chains.get(&full) {
        return Some(FailoverChain {
            entries: entries.clone(),
        });
    }
    chains
        .iter()
        .filter(|(key, _)| model_spec_matches(key, provider, model_id, models))
        .min_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, entries)| FailoverChain {
            entries: entries.clone(),
        })
}

/// Policy ownership uses the same declared destinations as chain walking.
fn model_spec_matches(
    spec: &str,
    provider: &str,
    model_id: &str,
    models: &[crate::models::ModelEntry],
) -> bool {
    crate::provider_metadata::split_provider_model_spec(spec).is_some_and(
        |(candidate_provider, candidate_model)| {
            crate::models::model_identities_match(
                models,
                provider,
                model_id,
                candidate_provider,
                candidate_model,
            )
        },
    )
}

fn model_specs_match(left: &str, right: &str, models: &[crate::models::ModelEntry]) -> bool {
    match (
        chain_spec_parts(left, models),
        chain_spec_parts(right, models),
    ) {
        (Some((left_provider, left_model, _)), Some((right_provider, right_model, _))) => {
            crate::models::model_identities_match(
                models,
                left_provider,
                left_model,
                right_provider,
                right_model,
            )
        }
        _ => left.eq_ignore_ascii_case(right),
    }
}

/// Cooldown FSM for the primary after a failover.
///
/// The primary stays quiesced until the cooldown elapses; a successful
/// failover-chain turn records the failure time; a fresh `should_use_primary`
/// check restores the primary afterwards.
#[derive(Debug, Clone)]
pub struct CooldownTracker {
    failed_at: Option<Instant>,
    cooldown: Duration,
    /// A restored deadline may be farther away than the configured interval
    /// after a wall-clock adjustment. Keep that interval without changing the
    /// duration a subsequent, newly observed failure will use.
    restored_remaining: Option<Duration>,
}

impl CooldownTracker {
    #[must_use]
    pub const fn new(cooldown_secs: u64) -> Self {
        Self {
            failed_at: None,
            cooldown: Duration::from_secs(cooldown_secs),
            restored_remaining: None,
        }
    }

    /// Record that the primary failed at `now`.
    pub const fn record_primary_failure(&mut self, now: Instant) {
        self.failed_at = Some(now);
        self.restored_remaining = None;
    }

    /// Whether the primary may be used again at `now`.
    #[must_use]
    pub fn should_use_primary(&self, now: Instant) -> bool {
        self.failed_at.is_none_or(|failed| {
            now.checked_duration_since(failed)
                .is_some_and(|elapsed| elapsed >= self.restored_remaining.unwrap_or(self.cooldown))
        })
    }

    /// Clear the tracker (primary succeeded).
    pub const fn reset(&mut self) {
        self.failed_at = None;
        self.restored_remaining = None;
    }

    /// Create a cooldown tracker restored from a restart-safe deadline (bd-gm481.2).
    /// If `now < deadline`, the exact remaining cooldown is tracked against a
    /// monotonic clock. If `now >= deadline`, the cooldown has elapsed.
    #[must_use]
    pub fn from_deadline(
        cooldown_secs: u64,
        deadline: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        Self::from_deadline_at(cooldown_secs, deadline, now, Instant::now())
    }

    fn from_deadline_at(
        cooldown_secs: u64,
        deadline: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
        monotonic_now: Instant,
    ) -> Self {
        // Do not round to milliseconds or synthesize a historical Instant:
        // rounding releases sub-millisecond deadlines early, clamping to the
        // configured duration loses clock-rollback time, and checked_sub can
        // fail for large durations even when the deadline has already passed.
        let remaining = (deadline - now).to_std().unwrap_or(Duration::ZERO);
        Self {
            failed_at: Some(monotonic_now),
            cooldown: Duration::from_secs(cooldown_secs),
            restored_remaining: Some(remaining),
        }
    }

    /// Deterministic test view of the failure timestamp.
    #[cfg(test)]
    pub(crate) fn failed_at(&self) -> Option<Instant> {
        self.failed_at
    }
}

/// Round-robin credential ring (bd-cv653.3.2): multiple keys per provider,
/// stable session affinity by hash, per-credential exponential backoff on 429.
#[derive(Debug, Clone)]
pub struct CredentialRing {
    keys: Vec<String>,
    backoff: Vec<CredentialBackoff>,
    /// Stable affinity index derived from the session hash at construction.
    affinity: usize,
}

#[derive(Debug, Clone, Copy, Default)]
struct CredentialBackoff {
    last_rate_limit: Option<Instant>,
    delay: Duration,
}

impl CredentialBackoff {
    fn is_cooling(self, now: Instant) -> bool {
        self.last_rate_limit
            .is_some_and(|failed_at| now.saturating_duration_since(failed_at) < self.delay)
    }
}

impl CredentialRing {
    fn deduplicate_keys(keys: &mut Vec<String>) {
        let mut seen = HashSet::with_capacity(keys.len());
        keys.retain(|key| seen.insert(key.clone()));
    }

    /// Build a ring from a non-empty key list with session-affinity index.
    /// Repeated credentials share one slot, retaining their configured order.
    #[must_use]
    pub fn new(mut keys: Vec<String>, session_hash: u64) -> Option<Self> {
        Self::deduplicate_keys(&mut keys);
        if keys.is_empty() {
            return None;
        }
        // Hash-first modulo keeps the affinity index within pointer width on
        // every target (no u64→usize truncation).
        let affinity = usize::try_from(session_hash % keys.len() as u64).unwrap_or(0);
        let backoff = vec![CredentialBackoff::default(); keys.len()];
        Some(Self {
            keys,
            backoff,
            affinity,
        })
    }

    /// Replace a non-empty configured key list without forgetting the failure
    /// history of credentials that remain. New keys start healthy, and the
    /// caller's affinity is recalculated even when only its auth path changed.
    /// An empty list leaves the ring unchanged and returns false.
    pub(crate) fn reconfigure(&mut self, mut keys: Vec<String>, session_hash: u64) -> bool {
        Self::deduplicate_keys(&mut keys);
        if keys.is_empty() {
            return false;
        }
        let affinity = usize::try_from(session_hash % keys.len() as u64).unwrap_or(0);
        if self.keys != keys {
            let previous: HashMap<&str, CredentialBackoff> = self
                .keys
                .iter()
                .zip(&self.backoff)
                .map(|(key, backoff)| (key.as_str(), *backoff))
                .collect();
            let backoff = keys
                .iter()
                .map(|key| previous.get(key.as_str()).copied().unwrap_or_default())
                .collect();
            drop(previous);
            self.keys = keys;
            self.backoff = backoff;
        }
        self.affinity = affinity;
        true
    }

    /// The current usable key at `now`: the affinity key when healthy, else
    /// the next key without an active backoff; `None` when all are cooling.
    #[must_use]
    pub fn current_key(&self, now: Instant) -> Option<&str> {
        let usable = |idx: usize| !self.backoff[idx].is_cooling(now);
        if usable(self.affinity) {
            return Some(self.keys[self.affinity].as_str());
        }
        (0..self.keys.len())
            .find(|&idx| usable(idx))
            .map(|idx| self.keys[idx].as_str())
    }

    /// Time until at least one configured key becomes usable. The production
    /// ring caps each cooldown at five minutes; this never introduces a wait.
    #[must_use]
    pub(crate) fn next_usable_after(&self, now: Instant) -> Duration {
        self.backoff
            .iter()
            .map(|backoff| {
                backoff.last_rate_limit.map_or(Duration::ZERO, |failed_at| {
                    backoff
                        .delay
                        .saturating_sub(now.saturating_duration_since(failed_at))
                })
            })
            .min()
            .unwrap_or(Duration::ZERO)
    }

    /// Report a 429 for `key`: repeated failures double the previous delay,
    /// clamped to `max`, even if its previous cooldown already expired.
    /// Success, rather than elapsed time, resets the failure history.
    ///
    /// Returns the new expiry when the key exists and the deadline fits in an
    /// `Instant`. An unrepresentable deadline still leaves the key cooling;
    /// elapsed-time checks do not overflow or accidentally release it.
    pub fn report_rate_limited(
        &mut self,
        key: &str,
        now: Instant,
        base: Duration,
        max: Duration,
    ) -> Option<Instant> {
        let idx = self.keys.iter().position(|k| k == key)?;
        let backoff = &mut self.backoff[idx];
        let delay = if backoff.last_rate_limit.is_some() {
            backoff.delay.saturating_mul(2).max(base)
        } else {
            base
        }
        .min(max);
        backoff.last_rate_limit = Some(now);
        backoff.delay = delay;
        now.checked_add(delay)
    }

    /// A successful provider request resets only the credential it used.
    /// A request that started before the latest 429 cannot erase a newer
    /// cooldown when its older stream finally completes.
    pub fn report_success(&mut self, key: &str, started_at: Instant) -> bool {
        let Some(idx) = self.keys.iter().position(|candidate| candidate == key) else {
            return false;
        };
        let backoff = &mut self.backoff[idx];
        if backoff
            .last_rate_limit
            .is_some_and(|failed_at| started_at <= failed_at)
        {
            return false;
        }
        *backoff = CredentialBackoff::default();
        true
    }

    /// All keys currently cooling (observability/testing).
    #[must_use]
    pub(crate) fn cooling_count(&self, now: Instant) -> usize {
        self.backoff
            .iter()
            .filter(|backoff| backoff.is_cooling(now))
            .count()
    }

    /// Masked key fingerprints for diagnostics (never logs raw secrets).
    #[must_use]
    pub(crate) fn key_fingerprints(&self) -> Vec<String> {
        self.keys
            .iter()
            .map(|key| {
                let len = key.len();
                let tail: String = key
                    .chars()
                    .rev()
                    .take(2)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                format!("len{len}/..{tail}")
            })
            .collect()
    }
}

/// Stable per-session hash for credential affinity (FNV-1a over the id).
#[must_use]
pub fn session_affinity_hash(session_id: &str) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    for byte in session_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Path-scope resolution (bd-cv653.3.2): given cwd and the configured
/// overrides, return the winning override (longest matching prefix), if any.
pub fn best_scope_override<'a>(
    overrides: &'a [crate::config::ModelScopeOverride],
    cwd: &std::path::Path,
) -> Option<&'a crate::config::ModelScopeOverride> {
    overrides
        .iter()
        .filter(|ov| {
            let scope = expand_tilde(&ov.path);
            cwd.starts_with(&scope)
        })
        .max_by_key(|ov| ov.path.len())
}

fn expand_tilde(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return std::path::PathBuf::from(home).join(rest);
    }
    std::path::PathBuf::from(path)
}

/// Whether a provider id is disabled by the effective configuration for cwd.
pub fn provider_is_disabled(
    disabled: &[String],
    scope: Option<&crate::config::ModelScopeOverride>,
    provider: &str,
) -> bool {
    let in_list = |list: &[String]| {
        list.iter()
            .any(|entry| crate::provider_metadata::provider_ids_match(entry.trim(), provider))
    };
    if let Some(scope_list) = scope.and_then(|ov| ov.disabled_providers.as_deref())
        && in_list(scope_list)
    {
        return true;
    }
    in_list(disabled)
}

/// The identity a fallback chain started from, recorded so a cooldown has
/// something to return to.
///
/// Neither the Session header nor the newest `ModelChange` can answer this
/// after a committed failover: both advance to the fallback. The thinking level
/// is the one the user actually asked for, not the level a fallback clamped it
/// to, so restoring gives back what they configured rather than what the detour
/// allowed (bd-gm481.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailoverPrimary {
    /// Provider id the chain started from.
    pub provider: String,
    /// Model id the chain started from.
    pub model_id: String,
    /// The level requested before any swap clamped it.
    pub requested_thinking_level: crate::model::ThinkingLevel,
}

/// Cross-turn failover bookkeeping: where the chain walk left off, what to
/// return to, and when the cooldown on returning started.
///
/// Print mode and the RPC server each grew their own copy of these four fields
/// and the operations over them, down to the same "record the primary only on
/// the FIRST swap" rule. Keeping one definition is what lets a third surface —
/// the interactive stacks, where a configured chain is currently inert — adopt
/// failover without becoming a third copy (bd-u2qv4).
///
/// Durable restart-safe failover provenance is recorded on Session `ModelChange`
/// entries and restored upon session open (bd-gm481.2).
#[derive(Debug, Default)]
pub struct FailoverState {
    cooldown: Option<CooldownTracker>,
    primary: Option<FailoverPrimary>,
    active: Option<(String, String)>,
    chain_position: usize,
    lifecycle_id: Option<String>,
    source: Option<FailoverSource>,
}

/// Process-local identity of the branch record that supplied a cooldown.
/// Full provenance matters because sibling branches can share a lifecycle and
/// cursor while recording different deadlines. Entry identity also separates
/// older records without lifecycle IDs or usable deadlines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FailoverSource {
    session_id: String,
    entry_id: Option<String>,
    entry_parent_id: Option<String>,
    entry_timestamp: String,
    provenance: crate::session::ModelChangeFailover,
}

impl FailoverSource {
    pub(crate) fn from_session(session: &crate::session::Session) -> Option<Self> {
        let change = session.active_failover_model_change_for_current_path()?;
        Some(Self {
            session_id: session.header.id.clone(),
            entry_id: change.base.id.clone(),
            entry_parent_id: change.base.parent_id.clone(),
            entry_timestamp: change.base.timestamp.clone(),
            provenance: change.failover.clone()?,
        })
    }
}

/// Constituent components of a `FailoverState`.
pub type FailoverParts = (
    Option<CooldownTracker>,
    Option<FailoverPrimary>,
    Option<(String, String)>,
    usize,
    Option<String>,
);

impl FailoverState {
    /// Build from configuration. The cooldown tracker is absent when no
    /// fallback chain is configured: with no chain there is nothing to fail
    /// over to and nothing to restore from.
    #[must_use]
    pub fn new(config: &crate::config::Config) -> Self {
        Self {
            cooldown: config
                .retry
                .as_ref()
                .and_then(|retry| retry.fallback_chains.as_ref())
                .map(|_| CooldownTracker::new(config.failover_cooldown_secs())),
            primary: None,
            active: None,
            chain_position: 0,
            lifecycle_id: None,
            source: None,
        }
    }

    /// Build with no cooldown tracker, for a session that has no chain
    /// configured: there is nothing to fail over to and nothing to restore.
    #[must_use]
    pub const fn new_empty() -> Self {
        Self {
            cooldown: None,
            primary: None,
            active: None,
            chain_position: 0,
            lifecycle_id: None,
            source: None,
        }
    }

    /// Build with an explicit cooldown, for a caller that configures failover
    /// directly rather than from a [`crate::config::Config`].
    #[must_use]
    pub fn with_cooldown_secs(cooldown_secs: u64) -> Self {
        Self {
            cooldown: Some(CooldownTracker::new(cooldown_secs)),
            ..Self::default()
        }
    }

    /// Reconstruct cross-turn failover bookkeeping from a persisted session
    /// record (bd-gm481.2). If the session's active branch path ends on an
    /// unrestored failover swap, its primary, active fallback, chain position,
    /// and restart-safe cooldown deadline are restored.
    #[must_use]
    pub fn reconstruct_from_session(
        session: &crate::session::Session,
        configured_cooldown_secs: u64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let mut state = Self::with_cooldown_secs(configured_cooldown_secs);
        state.reconcile_from_session(session, configured_cooldown_secs, now);
        state
    }

    /// Keep a running monotonic timer only while its exact branch record is
    /// unchanged. A manual selection clears recovery state; another branch's
    /// failover record supplies its own cursor and restart-safe cooldown.
    pub(crate) fn reconcile_from_session(
        &mut self,
        session: &crate::session::Session,
        configured_cooldown_secs: u64,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        let Some(source) = FailoverSource::from_session(session) else {
            self.clear();
            return;
        };
        if self.source.as_ref() == Some(&source)
            && self.chain_position == source.provenance.chain_position.unwrap_or(0)
        {
            return;
        }
        *self =
            Self::reconstruct_from_provenance(&source.provenance, configured_cooldown_secs, now);
        self.source = Some(source);
    }

    /// Reconstruct cross-turn failover bookkeeping from explicit provenance
    /// (bd-gm481.2).
    #[must_use]
    pub fn reconstruct_from_provenance(
        provenance: &crate::session::ModelChangeFailover,
        configured_cooldown_secs: u64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let primary = FailoverPrimary {
            provider: provenance.primary_provider.clone(),
            model_id: provenance.primary_model_id.clone(),
            requested_thinking_level: provenance
                .primary_thinking_level
                .as_deref()
                .and_then(|s| s.parse().ok())
                .unwrap_or_default(),
        };
        let active = (
            provenance.fallback_provider.clone(),
            provenance.fallback_model_id.clone(),
        );
        let chain_position = provenance.chain_position.unwrap_or(0);
        let cooldown_secs = provenance.cooldown_secs.unwrap_or(configured_cooldown_secs);
        let cooldown = provenance
            .cooldown_deadline
            .as_deref()
            .and_then(|dl| chrono::DateTime::parse_from_rfc3339(dl).ok())
            .map_or_else(
                || {
                    // An active failover without a usable deadline is not
                    // evidence that the failed primary has recovered. Older
                    // records and malformed timestamps restart the interval.
                    let mut tracker = CooldownTracker::new(cooldown_secs);
                    tracker.record_primary_failure(Instant::now());
                    tracker
                },
                |deadline| {
                    CooldownTracker::from_deadline(
                        cooldown_secs,
                        deadline.with_timezone(&chrono::Utc),
                        now,
                    )
                },
            );
        Self {
            cooldown: Some(cooldown),
            primary: Some(primary),
            active: Some(active),
            chain_position,
            lifecycle_id: provenance.lifecycle_id.clone(),
            source: None,
        }
    }

    /// The identity the chain started from, once a swap has committed.
    #[must_use]
    pub const fn primary(&self) -> Option<&FailoverPrimary> {
        self.primary.as_ref()
    }

    /// The fallback currently installed, if any.
    #[must_use]
    pub const fn active(&self) -> Option<&(String, String)> {
        self.active.as_ref()
    }

    /// Where the next walk resumes, carried across turns so a later turn
    /// continues the chain instead of restarting it.
    #[must_use]
    pub const fn chain_position(&self) -> usize {
        self.chain_position
    }

    /// Record where a walk finished, whether or not it swapped.
    pub const fn set_chain_position(&mut self, position: usize) {
        self.chain_position = position;
    }

    /// Active failover lifecycle ID, if any.
    #[must_use]
    pub fn lifecycle_id(&self) -> Option<&str> {
        self.lifecycle_id.as_deref()
    }

    /// Set or update the active failover lifecycle ID.
    pub fn set_lifecycle_id(&mut self, id: Option<String>) {
        self.lifecycle_id = id;
        self.source = None;
    }

    /// Cooldown tracker, if configured.
    #[must_use]
    pub const fn cooldown(&self) -> Option<&CooldownTracker> {
        self.cooldown.as_ref()
    }

    /// Deconstruct into constituent state components.
    #[must_use]
    pub fn into_parts(self) -> FailoverParts {
        (
            self.cooldown,
            self.primary,
            self.active,
            self.chain_position,
            self.lifecycle_id,
        )
    }

    /// The identity a fresh swap should record as its primary: the one already
    /// recorded when a chain is in flight, else the live identity.
    ///
    /// A second hop moves away from a FALLBACK, and the identity to return to
    /// is still the model the chain started from (bd-oqo03.1).
    #[must_use]
    pub fn primary_for_swap(&self, live: FailoverPrimary) -> FailoverPrimary {
        self.primary.clone().unwrap_or(live)
    }

    /// Record a committed swap away from `primary` onto `active`, starting the
    /// cooldown on returning to the primary.
    pub fn record_swap(
        &mut self,
        primary: FailoverPrimary,
        active: (String, String),
        now: std::time::Instant,
    ) {
        self.source = None;
        if self.primary.is_none() {
            self.primary = Some(primary);
        }
        self.active = Some(active);
        if let Some(tracker) = self.cooldown.as_mut() {
            tracker.record_primary_failure(now);
        }
    }

    /// Whether the primary may be used again at `now`. False with no chain
    /// configured and nothing to restore.
    #[must_use]
    pub fn should_restore_primary(&self, now: std::time::Instant) -> bool {
        self.primary.is_some()
            && self
                .cooldown
                .as_ref()
                .is_some_and(|tracker| tracker.should_use_primary(now))
    }

    /// The primary is back; the chain starts over from the top next time.
    pub fn clear(&mut self) {
        self.source = None;
        self.primary = None;
        self.active = None;
        self.chain_position = 0;
        self.lifecycle_id = None;
        if let Some(tracker) = self.cooldown.as_mut() {
            tracker.reset();
        }
    }
}

/// Cursor over a fallback chain that yields only the specs worth considering.
///
/// The live model and any spec already walked earlier in the same chain are
/// skipped: installing either emits a phantom `FailoverStart`/`FailoverEnd`
/// pair and spends a unit of `max_failovers_per_turn` on a no-op (bd-oqo03.1).
/// The walk is bounded by the chain, never by that per-turn cap — bounding the
/// cursor by the cap let malformed, uncredentialed, unconstructible, current
/// or duplicate entries consume the budget and hide a later valid entry.
///
/// Print mode and the RPC server each had their own copy of exactly this
/// cursor arithmetic, and both off-by-one bugs in the family (bd-oqo03,
/// bd-oqo03.1) had to be found and fixed twice. One definition now, so the
/// interactive surfaces can walk a chain without inheriting a third copy
/// (bd-u2qv4).
///
/// [`Self::position`] is the resume point for the NEXT turn: one past the
/// entry last yielded. Callers persist it only once a swap actually commits.
pub struct FailoverWalk<'a> {
    entries: &'a [String],
    position: usize,
    current_provider: &'a str,
    current_model: &'a str,
}

impl<'a> FailoverWalk<'a> {
    /// Start (or resume, via `position`) a walk of `chain` while
    /// `current_provider`/`current_model` are live.
    #[must_use]
    pub const fn new(
        chain: &'a FailoverChain,
        position: usize,
        current_provider: &'a str,
        current_model: &'a str,
    ) -> Self {
        Self {
            entries: chain.entries.as_slice(),
            position,
            current_provider,
            current_model,
        }
    }

    /// The next candidate spec and the chain index it occupies, advancing past
    /// it. The index is captured BEFORE the advance: reporting the post-advance
    /// cursor as the chain index is off by one (bd-oqo03).
    /// Pass the full catalog so separately declared providers are not skipped
    /// as aliases of the live model or of earlier entries.
    pub fn next_spec(&mut self, models: &[crate::models::ModelEntry]) -> Option<(usize, &'a str)> {
        while self.position < self.entries.len() {
            let index = self.position;
            let spec = self.entries[index].as_str();
            self.position += 1;
            let is_current = chain_spec_parts(spec, models).is_some_and(|(provider, model, _)| {
                crate::models::model_identities_match(
                    models,
                    provider,
                    model,
                    self.current_provider,
                    self.current_model,
                )
            });
            let is_duplicate = self.entries[..index]
                .iter()
                .any(|earlier| model_specs_match(earlier, spec, models));
            if is_current || is_duplicate {
                continue;
            }
            return Some((index, spec));
        }
        None
    }

    /// Where the next turn resumes: one past the entry last yielded.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.position
    }
}

/// Resolve one `provider/model` chain spec against the configured model list.
///
/// Native providers can resolve unlisted models from their routing defaults.
/// A separately declared provider keeps its own identity and cannot borrow
/// a built-in alias's route. `None` lets the walk try its next configured spec.
#[must_use]
pub fn resolve_chain_spec(
    spec: &str,
    models: &[crate::models::ModelEntry],
) -> Option<crate::models::ModelEntry> {
    resolve_chain_selection(spec, models).map(|(entry, _)| entry)
}

/// Resolve a fallback destination and its optional effort. A registered literal
/// ID wins over suffix parsing, preserving local model tags such as `:high`.
#[must_use]
pub fn resolve_chain_selection(
    spec: &str,
    models: &[crate::models::ModelEntry],
) -> Option<(
    crate::models::ModelEntry,
    Option<crate::model::ThinkingLevel>,
)> {
    let (provider, model_id, thinking) = chain_spec_parts(spec, models)?;
    crate::models::resolve_model_entry(models, provider, model_id).map(|entry| (entry, thinking))
}

fn chain_spec_parts<'a>(
    spec: &'a str,
    models: &[crate::models::ModelEntry],
) -> Option<(&'a str, &'a str, Option<crate::model::ThinkingLevel>)> {
    let (provider, model_id) = crate::provider_metadata::split_provider_model_spec(spec)?;
    if crate::models::find_model_entry(models, provider, model_id).is_none()
        && let Some((model, suffix)) = model_id.rsplit_once(':')
        && let Ok(thinking) = suffix.parse::<crate::model::ThinkingLevel>()
    {
        return Some((provider, model, Some(thinking)));
    }
    Some((provider, model_id, None))
}

// ---------------------------------------------------------------------------
// Shared retry policy (bd-u2qv4)
//
// Print mode (`src/main.rs`) and the RPC server (`src/rpc.rs`) each grew their
// own copy of this policy, and the copies have already drifted. The functions
// below are the single definition both surfaces call, so a third consumer —
// the interactive stacks, which today have no provider retry or failover at
// all — can adopt the same policy instead of becoming a fourth copy.
//
// Everything here is pure: no I/O, no surface types, no session mutation.
// Whether to sleep, what to emit, and how to resume the turn stay with the
// caller, because those genuinely differ per surface.
// ---------------------------------------------------------------------------

/// Exponential backoff delay for same-provider retry `attempt` (1-based).
///
/// `attempt` 0 and 1 both yield `base_delay_ms`; each later attempt doubles,
/// capped at `max_delay_ms`. Saturating throughout so a large attempt count
/// clamps at the cap rather than overflowing.
#[must_use]
pub fn retry_delay_ms(base_delay_ms: u32, max_delay_ms: u32, attempt: u32) -> u32 {
    let base = u64::from(base_delay_ms);
    let max = u64::from(max_delay_ms);
    let shift = attempt.saturating_sub(1);
    let multiplier = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
    let delay = base.saturating_mul(multiplier).min(max);
    u32::try_from(delay).unwrap_or(u32::MAX)
}

/// Terminal marker check (bd-8188r): does this error text describe a
/// session-persistence failure?
///
/// Such a failure means provider or tool side effects may already have
/// happened while the durable session record is missing or stale. Re-entering the
/// provider — retry, credential rotation, or model failover — could repeat
/// those effects, so callers must treat this as final regardless of what the
/// wrapped prose looks like.
///
/// `contains`, not `starts_with`: the flattened `Display` form embeds the
/// marker after `thiserror`'s own "Session error: " prefix. A false positive
/// merely refuses a retry, which is the safe direction.
#[must_use]
pub fn marks_session_persistence(error_text: &str) -> bool {
    error_text.contains(crate::error::Error::SESSION_PERSISTENCE_PREFIX)
        || error_text.contains("SESSION_PERSISTENCE_FAILED")
}

/// No credential is available until a local cooldown expires. Repeating the
/// current provider request cannot help; an eligible different provider may.
#[must_use]
pub fn marks_credential_pool_exhausted(error_text: &str) -> bool {
    error_text.contains(crate::auth::CREDENTIAL_POOL_EXHAUSTED)
}

/// Whether a completed turn that ended in [`StopReason::Error`] should be
/// retried against the same provider.
///
/// `context_window` is the active model's context window when the caller knows
/// it; supplying it lets [`crate::error::is_retryable_error`] recognise a
/// context overflow, which is never retryable. Print mode passed `None` here
/// while RPC supplied the real window, so the same overflow was retried on one
/// surface and refused on the other; callers that can resolve the window
/// should pass it.
#[must_use]
pub fn error_result_is_retryable(
    message: &crate::model::AssistantMessage,
    context_window: Option<u32>,
) -> bool {
    if !matches!(message.stop_reason, crate::model::StopReason::Error) {
        return false;
    }
    let error_text = message.error_message.as_deref().unwrap_or("Request error");
    // Terminal markers and authentication outrank transient-looking prose.
    // In particular, a mixed 401/429 response must not spend the retry budget.
    if marks_session_persistence(error_text) || is_auth_failure(&error_text.to_ascii_lowercase()) {
        return false;
    }
    provider_text_is_retryable(error_text, Some(message.usage.input), context_window)
}

/// Only provider/transport failures can justify another provider call.
///
/// A local tool, configuration, extension or session failure cannot be repaired by
/// re-entering the provider, even when its diagnostic quotes a transient error.
const fn is_provider_call_error(error: &crate::error::Error) -> bool {
    matches!(
        error,
        crate::error::Error::Api(_)
            | crate::error::Error::Provider { .. }
            | crate::error::Error::Io(_)
    )
}

/// Whether a failed provider call reported through [`crate::error::Error`]
/// should be retried against the same provider.
///
/// Local errors and terminal markers are refused before classification.
/// For provider/transport errors, [`crate::error::Error::is_transient`] walks
/// the typed source chain without depending on flattened message text, then
/// prose-only failures use text matching (pi_agent_rust#118).
#[must_use]
pub fn call_error_is_retryable(error: &crate::error::Error) -> bool {
    if !is_provider_call_error(error) {
        return false;
    }
    let error_text = error.to_string();
    let lower = error_text.to_ascii_lowercase();
    if marks_session_persistence(&error_text)
        || marks_credential_pool_exhausted(&error_text)
        || is_auth_failure(&lower)
        || crate::error::is_context_overflow(&error_text, None, None)
        || response_refuses_retry(&lower)
    {
        return false;
    }
    error.is_transient() || provider_text_is_retryable(&error_text, None, None)
}

/// Classify a failed provider call without discarding its typed transport cause.
///
/// A connection reset or EOF can carry an opaque diagnostic. Reclassifying only
/// its Display text after the retry policy admitted a fallback would silently
/// reject that fallback. Local failures and terminal provider refusals retain
/// the same precedence as same-provider retry admission.
#[must_use]
pub fn classify_call_failover(error: &crate::error::Error) -> Option<FailoverClass> {
    if !is_provider_call_error(error) {
        return None;
    }
    classify_failover(&error.to_string())
        .or_else(|| call_error_is_retryable(error).then_some(FailoverClass::Transient))
}

/// The outcome of one provider attempt, borrowed for classification.
#[derive(Debug, Clone, Copy)]
pub enum TurnOutcome<'a> {
    /// The provider returned a message, which may itself carry an error stop.
    Completed(&'a crate::model::AssistantMessage),
    /// The call failed before a message could be produced.
    Failed(&'a crate::error::Error),
}

/// Actual provider quota failures may update credential cooldowns after their
/// transcript is durable. Local refusals, synthetic pool exhaustion, aborts,
/// and persistence errors are not new evidence against a credential.
#[must_use]
pub fn is_credential_rate_limit(outcome: TurnOutcome<'_>) -> bool {
    let text = match outcome {
        TurnOutcome::Completed(message)
            if message.stop_reason == crate::model::StopReason::Error =>
        {
            std::borrow::Cow::Borrowed(message.error_message.as_deref().unwrap_or(""))
        }
        TurnOutcome::Failed(error) if is_provider_call_error(error) => {
            std::borrow::Cow::Owned(error.to_string())
        }
        _ => return false,
    };
    !marks_credential_pool_exhausted(&text)
        && classify_failover(&text) == Some(FailoverClass::Quota)
}

/// Overflow can justify changing the context, never resending it unchanged.
/// Keep the ordinary recovery refusals ahead of this separate maintenance path:
/// a local/session failure or mixed authentication diagnostic must not trigger
/// summary-provider calls. Byte-size HTTP 413 refusals need token evidence.
#[must_use]
pub(crate) fn needs_context_compaction(
    outcome: TurnOutcome<'_>,
    context_window: Option<u32>,
) -> bool {
    let (error_text, input_tokens) = match outcome {
        TurnOutcome::Completed(message)
            if message.stop_reason == crate::model::StopReason::Error =>
        {
            (
                message
                    .error_message
                    .as_deref()
                    .unwrap_or("Request error")
                    .to_string(),
                Some(message.usage.input),
            )
        }
        TurnOutcome::Failed(error) if is_provider_call_error(error) => (error.to_string(), None),
        _ => return false,
    };
    let lower = error_text.to_ascii_lowercase();
    if marks_session_persistence(&error_text) || is_auth_failure(&lower) {
        return false;
    }
    if recovery_http_status(&lower) == Some(413)
        && input_tokens
            .zip(context_window)
            .is_none_or(|(tokens, window)| tokens <= u64::from(window))
    {
        return false;
    }
    crate::error::is_context_overflow(&error_text, input_tokens, context_window)
}

/// Why a turn must end without another provider call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalReason {
    /// bd-8188r: provider or tool side effects may already have happened while
    /// the durable session record is missing or stale, so re-entering the
    /// provider could repeat them. Final regardless of how transient the
    /// wrapped prose reads.
    SessionPersistence,
    /// Aborted locally. The user asked for this; do not retry it at them.
    Aborted,
}

/// What a surface should do after one provider attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnDecision {
    /// Hand the outcome back unchanged.
    Finish {
        /// False for an errored turn that has exhausted retry and failover.
        success: bool,
    },
    /// Re-issue against the same provider as attempt `attempt`, after
    /// `delay_ms`. Resume the turn rather than replaying it: only the failed
    /// request's incomplete output is stripped, so completed tool cycles are
    /// neither re-run nor re-billed (pi_agent_rust#125).
    Retry {
        /// 1-based attempt number, for the surface's retry events.
        attempt: u32,
        /// Backoff before re-entry.
        delay_ms: u32,
    },
    /// Walk the fallback chain. The caller resolves the next entry with
    /// [`FailoverWalk`]; a swap that commits resets the retry budget and spends
    /// one unit of `max_failovers_per_turn`.
    FailOver,
    /// Neither retry nor fail over, whatever the error text looks like.
    Terminal(TerminalReason),
}

/// The configured limits a turn is decided against.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Whether recovery may switch models at all.
    pub model_fallback: bool,
    /// Which eligible provider failures may switch models.
    pub fallback_on: FallbackOn,
    /// Same-provider retries allowed per chain entry.
    pub max_retries: u32,
    /// Successful fallback swaps allowed in one turn. The chain walk itself is
    /// bounded by the chain, not by this (bd-oqo03.1).
    pub max_failovers_per_turn: u32,
    /// First retry delay; each later attempt doubles it.
    pub base_delay_ms: u32,
    /// Ceiling for the doubling.
    pub max_delay_ms: u32,
}

impl RetryPolicy {
    /// Read the policy a surface should apply out of configuration.
    ///
    /// `None` means the user turned retry off, and a surface that gets `None`
    /// must hand a failed turn straight back rather than quietly substituting a
    /// default — the whole point of `retry.enabled = false` is that nobody
    /// re-enters the provider on the user's behalf.
    ///
    /// One reader for the recovery settings, so a surface adopting this policy
    /// cannot accidentally consult a different set (bd-u2qv4). Print mode
    /// supplies its own `max_retries` from the CLI and so builds its policy
    /// directly.
    #[must_use]
    pub fn from_config(config: &crate::config::Config) -> Option<Self> {
        config.retry_enabled().then(|| Self {
            model_fallback: config.model_fallback_enabled(),
            fallback_on: config.retry_fallback_on(),
            max_retries: config.retry_max_retries(),
            max_failovers_per_turn: config.max_failovers_per_turn(),
            base_delay_ms: config.retry_base_delay_ms(),
            max_delay_ms: config.retry_max_delay_ms(),
        })
    }
}

/// Where this turn has got to.
#[derive(Debug, Clone, Copy)]
pub struct TurnProgress {
    /// Same-provider retries already spent against the current entry.
    pub retry_count: u32,
    /// Fallback swaps already committed in this turn.
    pub failovers_this_turn: u32,
    /// Whether the surface can still retry without corrupting what the user
    /// has already seen. Print mode refuses once visible bytes have been
    /// streamed to a terminal; surfaces with no such constraint pass `true`.
    pub stream_can_retry: bool,
}

/// Decide what to do after one provider attempt.
///
/// This is the whole retry/failover policy, and it is pure: no I/O, no session
/// mutation, no surface types. Sleeping, emitting events, restoring the turn
/// tail and swapping the provider stay with the caller, because those genuinely
/// differ between print mode, RPC and the interactive stacks — the policy does
/// not, and three hand-rolled copies of it would drift the way the first two
/// already have (bd-u2qv4).
///
/// `context_window` is the active model's window when the caller can resolve
/// it. Supplying it lets a context overflow be recognised as never-retryable;
/// omitting it means an overflow is retried until the budget is spent.
#[must_use]
pub fn decide(
    outcome: TurnOutcome<'_>,
    progress: &TurnProgress,
    policy: &RetryPolicy,
    context_window: Option<u32>,
) -> TurnDecision {
    let retry = || TurnDecision::Retry {
        attempt: progress.retry_count.saturating_add(1),
        delay_ms: retry_delay_ms(
            policy.base_delay_ms,
            policy.max_delay_ms,
            progress.retry_count.saturating_add(1),
        ),
    };
    let budget_left = progress.retry_count < policy.max_retries && progress.stream_can_retry;
    // A fallback also re-enters the provider. A surface that cannot retract
    // visible output must not bypass its no-retry boundary by changing models.
    let may_fail_over = policy.model_fallback
        && progress.stream_can_retry
        && progress.failovers_this_turn < policy.max_failovers_per_turn;

    // Each outcome shape decides only what is specific to it — whether the turn
    // is terminal, and whether its failure is retryable. The budget arithmetic
    // that follows is the same for both, and keeping it in one place is what
    // stops the two from drifting again.
    let (same_provider_is_worth_another_try, failure_can_fail_over) = match outcome {
        TurnOutcome::Completed(message) => {
            match message.stop_reason {
                crate::model::StopReason::Aborted => {
                    return TurnDecision::Terminal(TerminalReason::Aborted);
                }
                crate::model::StopReason::Error => {}
                _ => return TurnDecision::Finish { success: true },
            }
            let error_text = message.error_message.as_deref().unwrap_or("Request error");
            if marks_session_persistence(error_text) {
                return TurnDecision::Terminal(TerminalReason::SessionPersistence);
            }
            if is_auth_failure(&error_text.to_ascii_lowercase()) {
                return TurnDecision::Finish { success: false };
            }
            // Keep token-count evidence here, before the chain walk reduces
            // an error to prose. Otherwise a silent overflow becomes a 503
            // failover when classify_failover can no longer see the usage.
            if crate::error::is_context_overflow(
                error_text,
                Some(message.usage.input),
                context_window,
            ) {
                return TurnDecision::Finish { success: false };
            }
            let retryable = error_result_is_retryable(message, context_window);
            (
                retryable,
                policy.fallback_on.allows(error_text)
                    && (retryable || classify_failover(error_text).is_some()),
            )
        }
        TurnOutcome::Failed(error) => {
            if matches!(error, crate::error::Error::Aborted) {
                return TurnDecision::Terminal(TerminalReason::Aborted);
            }
            // A persistence marker remains terminal after a boundary flattens
            // and rewraps it as Api, Provider, Io, or another Session error.
            let error_text = error.to_string();
            if marks_session_persistence(&error_text) {
                return TurnDecision::Terminal(TerminalReason::SessionPersistence);
            }
            if !is_provider_call_error(error)
                || is_auth_failure(&error_text.to_ascii_lowercase())
                || crate::error::is_context_overflow(&error_text, None, context_window)
            {
                return TurnDecision::Finish { success: false };
            }
            let retryable = call_error_is_retryable(error);
            (
                retryable,
                policy.fallback_on.allows(&error_text)
                    && (retryable || classify_failover(&error_text).is_some()),
            )
        }
    };

    if budget_left && same_provider_is_worth_another_try {
        return retry();
    }
    // An unclassified failure is not evidence that another provider can fix
    // the request. Do not open a recovery lifecycle just because budget remains.
    if may_fail_over && failure_can_fail_over {
        return TurnDecision::FailOver;
    }
    TurnDecision::Finish { success: false }
}

#[cfg(test)]
mod logical_turn_event_tests {
    use super::LogicalTurnEventState;
    use crate::agent::AgentEvent;
    use crate::model::{
        AssistantMessage, ContentBlock, CustomMessage, Message, StopReason, TextContent,
        ToolResultMessage, UserContent, UserMessage,
    };
    use std::sync::Arc;

    fn start() -> AgentEvent {
        AgentEvent::AgentStart {
            session_id: Arc::from("logical-turn"),
        }
    }

    fn assistant(reason: StopReason) -> Message {
        Message::assistant(AssistantMessage {
            stop_reason: reason,
            ..AssistantMessage::default()
        })
    }

    fn end(messages: Vec<Message>) -> AgentEvent {
        AgentEvent::AgentEnd {
            session_id: Arc::from("logical-turn"),
            messages,
            error: None,
        }
    }

    fn steering() -> Vec<Message> {
        vec![
            Message::User(UserMessage {
                content: UserContent::Text("preserve this correction".to_string()),
                timestamp: 1,
            }),
            Message::Custom(CustomMessage {
                content: "preserve this extension message".to_string(),
                custom_type: "steering".to_string(),
                display: false,
                details: None,
                timestamp: 2,
            }),
        ]
    }

    fn completed_tool_result() -> Message {
        Message::tool_result(ToolResultMessage {
            tool_call_id: "completed-call".to_string(),
            tool_name: "write".to_string(),
            content: vec![ContentBlock::Text(TextContent::new("already written"))],
            details: None,
            is_error: false,
            timestamp: 0,
        })
    }

    #[test]
    fn recovered_turn_retains_input_and_completed_tools_without_failed_tails() {
        let user = Message::User(UserMessage {
            content: UserContent::Text("edit once".to_string()),
            timestamp: 0,
        });
        let call = assistant(StopReason::ToolUse);
        let result = Message::tool_result(ToolResultMessage {
            tool_call_id: "write-once".to_string(),
            tool_name: "write".to_string(),
            content: vec![ContentBlock::Text(TextContent::new("file written"))],
            details: None,
            is_error: false,
            timestamp: 0,
        });
        let completed = vec![user, call, result];
        let mut attempt = completed.clone();
        attempt.push(assistant(StopReason::Error));
        attempt.extend(steering());
        let mut state = LogicalTurnEventState::default();
        assert!(matches!(
            state.observe(start()),
            Some(AgentEvent::AgentStart { .. })
        ));
        assert!(state.observe(end(attempt)).is_none());
        assert!(
            !state.is_finished(),
            "an attempt end does not acknowledge its save"
        );
        state.restored_tail();
        assert!(state.observe(start()).is_none());
        let reply = assistant(StopReason::Stop);
        assert!(state.observe(end(vec![reply.clone()])).is_none());
        let Some(AgentEvent::AgentEnd {
            messages, error, ..
        }) = state.finish(None)
        else {
            panic!("one final logical end");
        };
        let mut expected = completed;
        expected.extend(steering());
        expected.push(reply.clone());
        assert_eq!(
            serde_json::to_value(messages).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert!(error.is_none());
        assert!(state.finish(Some("late error".to_string())).is_none());
        assert!(
            state
                .observe(AgentEvent::MessageEnd { message: reply })
                .is_none()
        );
    }

    #[test]
    fn rewind_preserves_steering_and_stops_at_completed_work() {
        for reason in [StopReason::Error, StopReason::Aborted] {
            for barrier in [
                assistant(StopReason::Stop),
                assistant(StopReason::ToolUse),
                completed_tool_result(),
            ] {
                let retained = vec![assistant(StopReason::Error), barrier];
                // ubs:ignore[rust.collections.clone-in-loop] Independent expected state for each test case.
                let mut attempt = retained.clone();
                attempt.push(assistant(reason));
                attempt.extend(steering());
                let mut state = LogicalTurnEventState::default();
                let _ = state.observe(start());
                let _ = state.observe(end(attempt));
                state.restored_tail();
                // Repeated acknowledgement cannot consume any completed
                // response, tool result, or the input preceding it.
                state.restored_tail();
                let Some(AgentEvent::AgentEnd { messages, .. }) = state.finish(None) else {
                    panic!("one logical end");
                };
                let mut expected = retained;
                expected.extend(steering());
                assert_eq!(
                    serde_json::to_value(messages).unwrap(),
                    serde_json::to_value(expected).unwrap()
                );
            }
        }
    }

    #[test]
    fn rejected_rewind_keeps_failed_output_and_reports_the_later_failure() {
        for final_error in [
            "Retry aborted",
            "session save failed",
            "fallback setup failed",
        ] {
            let mut state = LogicalTurnEventState::default();
            let _ = state.observe(start());
            let failed = assistant(StopReason::Error);
            let mut expected = vec![failed];
            expected.extend(steering());
            // ubs:ignore[rust.collections.clone-in-loop] Snapshot must survive the consuming event API.
            let _ = state.observe(end(expected.clone()));
            // No successful restoration occurred, so the failed tail is still
            // part of the current conversation and must not disappear.
            let Some(AgentEvent::AgentEnd {
                messages, error, ..
            }) = state.finish(Some(final_error.to_string()))
            else {
                panic!("one terminal result even without another provider attempt");
            };
            assert_eq!(error.as_deref(), Some(final_error));
            assert_eq!(
                serde_json::to_value(messages).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }

    #[test]
    fn abandoned_turn_cannot_publish_a_late_durability_acknowledgement() {
        let mut state = LogicalTurnEventState::default();
        let _ = state.observe(start());
        let _ = state.observe(end(vec![assistant(StopReason::Stop)]));
        assert!(state.abandon());
        assert!(!state.abandon());
        assert!(state.is_finished());
        assert!(state.observe(start()).is_none());
        assert!(state.finish(None).is_none());
    }
}

#[cfg(test)]
mod recovery_event_tests {
    use super::*;
    use crate::agent::AgentEvent;

    fn retry(attempt: u32, error: &str) -> AgentEvent {
        AgentEvent::AutoRetryStart {
            attempt,
            max_attempts: 3,
            delay_ms: 1,
            error_message: error.to_string(),
        }
    }

    fn fallback(attempt: u32, model: &str) -> AgentEvent {
        AgentEvent::FailoverStart {
            from_provider: "primary".to_string(),
            from_model: "original".to_string(),
            to_provider: "backup".to_string(),
            to_model: model.to_string(),
            class: "overload".to_string(),
            attempt,
            chain_index: attempt - 1,
        }
    }

    #[test]
    fn each_retry_attempt_finishes_before_its_successor_starts() {
        let mut lifecycle = RecoveryEventLifecycle::default();
        let [
            None,
            None,
            Some(AgentEvent::AutoRetryStart { attempt: 1, .. }),
        ] = lifecycle.observe(retry(1, "first failure"))
        else {
            panic!("first retry must open exactly one lifecycle");
        };
        let [
            Some(AgentEvent::AutoRetryEnd {
                success: false,
                attempt: 1,
                final_error: Some(error),
            }),
            None,
            Some(AgentEvent::AutoRetryStart { attempt: 2, .. }),
        ] = lifecycle.observe(retry(2, "retry one failed"))
        else {
            panic!("retry two must close retry one before opening");
        };
        assert_eq!(error, "retry one failed");
        assert!(matches!(
            lifecycle.finish(true, None),
            [
                Some(AgentEvent::AutoRetryEnd {
                    success: true,
                    attempt: 2,
                    final_error: None,
                }),
                None
            ]
        ));
        assert!(lifecycle.finish(true, None).iter().all(Option::is_none));
    }

    #[test]
    fn a_new_fallback_closes_the_failed_retry_and_previous_target_in_order() {
        let mut lifecycle = RecoveryEventLifecycle::default();
        let _ = lifecycle.observe(fallback(1, "first"));
        let _ = lifecycle.observe(retry(1, "first fallback overloaded"));
        let [
            Some(AgentEvent::AutoRetryEnd {
                success: false,
                attempt: 1,
                ..
            }),
            Some(AgentEvent::FailoverEnd {
                success: false,
                provider,
                model,
                restored_primary: false,
            }),
            Some(AgentEvent::FailoverStart {
                attempt: 2,
                to_model,
                ..
            }),
        ] = lifecycle.observe(fallback(2, "second"))
        else {
            panic!("old retry and fallback must close before the next hop");
        };
        assert_eq!((provider.as_str(), model.as_str()), ("backup", "first"));
        assert_eq!(to_model, "second");

        // The start owns the target identity even if a model transition
        // changes what the terminal emitter observes in the live runtime.
        let [
            None,
            None,
            Some(AgentEvent::FailoverEnd {
                success: true,
                provider,
                model,
                restored_primary: false,
            }),
        ] = lifecycle.observe(AgentEvent::FailoverEnd {
            success: true,
            provider: "later-provider".to_string(),
            model: "later-model".to_string(),
            restored_primary: false,
        })
        else {
            panic!("last fallback must close exactly once");
        };
        assert_eq!((provider.as_str(), model.as_str()), ("backup", "second"));
        assert!(lifecycle.finish(true, None).iter().all(Option::is_none));
    }

    #[test]
    fn terminal_failures_close_both_pending_lifecycles_once() {
        for error in [
            "Aborted",
            "session persistence failed",
            "failover setup failed",
        ] {
            let mut lifecycle = RecoveryEventLifecycle::default();
            let _ = lifecycle.observe(fallback(1, "first"));
            let _ = lifecycle.observe(retry(1, "overloaded"));
            let [
                Some(AgentEvent::AutoRetryEnd {
                    success: false,
                    attempt: 1,
                    final_error: Some(actual),
                }),
                Some(AgentEvent::FailoverEnd {
                    success: false,
                    model,
                    restored_primary: false,
                    ..
                }),
            ] = lifecycle.finish(false, Some(error.to_string()))
            else {
                panic!("terminal failure must close the retry before the fallback");
            };
            assert_eq!(actual, error);
            assert_eq!(model, "first");
            assert!(
                lifecycle
                    .observe(AgentEvent::AutoRetryEnd {
                        success: true,
                        attempt: 1,
                        final_error: None,
                    })
                    .iter()
                    .all(Option::is_none)
            );
            assert!(lifecycle.finish(true, None).iter().all(Option::is_none));
        }
    }

    #[test]
    fn cooldown_restoration_is_independent_of_the_finished_turn() {
        let mut lifecycle = RecoveryEventLifecycle::default();
        let _ = lifecycle.observe(fallback(1, "first"));
        let _ = lifecycle.finish(true, None);
        assert!(matches!(
            lifecycle.observe(AgentEvent::FailoverEnd {
                success: true,
                provider: "primary".to_string(),
                model: "original".to_string(),
                restored_primary: true,
            }),
            [
                None,
                None,
                Some(AgentEvent::FailoverEnd {
                    restored_primary: true,
                    ..
                })
            ]
        ));
    }
}

#[cfg(test)]
mod recovery_boundary_tests {
    use super::*;
    use crate::model::{AssistantMessage, StopReason, Usage};

    fn failure() -> AssistantMessage {
        AssistantMessage {
            content: Vec::new(),
            api: "test-api".into(),
            provider: "test-provider".into(),
            model: "test-model".into(),
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            stop_details: None,
            error_message: Some("503 service unavailable".into()),
            timestamp: 0,
        }
    }

    fn policy() -> RetryPolicy {
        RetryPolicy {
            model_fallback: true,
            fallback_on: FallbackOn::Any,
            max_retries: 3,
            max_failovers_per_turn: 2,
            base_delay_ms: 0,
            max_delay_ms: 0,
        }
    }

    fn progress(stream_can_retry: bool) -> TurnProgress {
        TurnProgress {
            retry_count: 0,
            failovers_this_turn: 0,
            stream_can_retry,
        }
    }

    #[test]
    fn visible_output_boundary_blocks_same_provider_and_cross_provider_reentry() {
        let message = failure();
        let error = crate::error::Error::api("503 service unavailable");
        for retries in [0, 3] {
            let policy = RetryPolicy {
                max_retries: retries,
                ..policy()
            };
            for outcome in [
                TurnOutcome::Completed(&message),
                TurnOutcome::Failed(&error),
            ] {
                assert_eq!(
                    decide(outcome, &progress(false), &policy, Some(8_192)),
                    TurnDecision::Finish { success: false }
                );
            }
        }
    }

    #[test]
    fn known_token_overflow_cannot_become_a_prose_only_failover() {
        let mut message = failure();
        message.usage.input = 8_193;
        for retries in [0, 3] {
            let policy = RetryPolicy {
                max_retries: retries,
                ..policy()
            };
            assert_eq!(
                decide(
                    TurnOutcome::Completed(&message),
                    &progress(true),
                    &policy,
                    Some(8_192)
                ),
                TurnDecision::Finish { success: false }
            );
        }
        // Missing evidence is not fabricated: unknown windows retain the
        // existing retry behavior for a genuinely transient-looking error.
        assert!(matches!(
            decide(
                TurnOutcome::Completed(&message),
                &progress(true),
                &policy(),
                None
            ),
            TurnDecision::Retry { .. }
        ));
    }

    #[test]
    fn explicit_context_overflow_does_not_walk_a_fallback_chain() {
        let error = crate::error::Error::api("maximum context length exceeded");
        assert_eq!(
            decide(
                TurnOutcome::Failed(&error),
                &progress(true),
                &policy(),
                None
            ),
            TurnDecision::Finish { success: false }
        );
    }

    #[test]
    fn recovery_boundaries_preserve_success_and_typed_terminal_reasons() {
        let mut message = failure();
        message.stop_reason = StopReason::Stop;
        message.error_message = None;
        assert_eq!(
            decide(
                TurnOutcome::Completed(&message),
                &progress(false),
                &policy(),
                None
            ),
            TurnDecision::Finish { success: true }
        );
        let aborted = crate::error::Error::Aborted;
        let persistence = crate::error::Error::session_persistence("503 while saving");
        for (error, reason) in [
            (&aborted, TerminalReason::Aborted),
            (&persistence, TerminalReason::SessionPersistence),
        ] {
            assert_eq!(
                decide(
                    TurnOutcome::Failed(error),
                    &progress(false),
                    &policy(),
                    None
                ),
                TurnDecision::Terminal(reason)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn classify_quota_and_overload_failover() {
        assert_eq!(
            classify_failover("429 Too Many Requests: rate limit exceeded"),
            Some(FailoverClass::Quota)
        );
        assert_eq!(
            classify_failover("insufficient_quota: you exceeded your current quota"),
            Some(FailoverClass::Quota)
        );
        assert_eq!(
            classify_failover("529 the model is overloaded"),
            Some(FailoverClass::Overload)
        );
        assert_eq!(
            classify_failover("503 service unavailable"),
            Some(FailoverClass::Overload)
        );
    }

    #[test]
    fn classify_auth_never_fails_over() {
        assert_eq!(classify_failover("401 unauthorized: invalid api key"), None);
        assert_eq!(classify_failover("403 forbidden"), None);
        // Auth wins even when quota words appear in the same message.
        assert_eq!(classify_failover("401 unauthorized: quota exceeded"), None);
    }

    #[test]
    fn classify_other_errors_do_not_failover() {
        assert_eq!(classify_failover("the model produced invalid JSON"), None);
        assert_eq!(classify_failover("context window exceeded"), None);
    }

    #[test]
    fn chain_lookup_prefers_role_then_exact_model() {
        let mut chains = HashMap::new();
        chains.insert("default".to_string(), vec!["openai/gpt-5-mini".to_string()]);
        chains.insert(
            "anthropic/claude-opus-4-7".to_string(),
            vec!["google/gemini-3-pro".to_string()],
        );
        assert_eq!(
            chain_for(&chains, "default", "anthropic", "claude-opus-4-7", &[])
                .unwrap()
                .entries,
            vec!["openai/gpt-5-mini".to_string()]
        );
        // Non-default role name that is not configured: falls to the exact model key.
        assert_eq!(
            chain_for(&chains, "task", "anthropic", "claude-opus-4-7", &[])
                .unwrap()
                .entries,
            vec!["google/gemini-3-pro".to_string()]
        );
        // The "default" role key matches any model by design; an UNCONFIGURED
        // role + unconfigured exact model yields no chain.
        assert!(chain_for(&chains, "task", "openai", "gpt-5.5", &[]).is_none());
    }

    #[test]
    fn chain_lookup_resolves_provider_aliases_and_spec_whitespace() {
        let chains = HashMap::from([(
            " gemini / GEMINI-Z ".to_string(),
            vec!["openai/gpt-y".to_string()],
        )]);
        for provider in ["google", "gemini", "GOOGLE"] {
            let resolved = chain_for(&chains, "task", provider, "gemini-z", &[])
                .expect("configured aliases must resolve like model selection");
            assert_eq!(resolved.entries, vec!["openai/gpt-y".to_string()]);
        }
    }

    #[test]
    fn chain_lookup_keeps_role_then_exact_key_precedence() {
        let chains = HashMap::from([
            ("task".to_string(), vec!["role/winner".to_string()]),
            (
                "google/gemini-z".to_string(),
                vec!["exact/winner".to_string()],
            ),
            (
                "GOOGLE/GEMINI-Z".to_string(),
                vec!["case/alternative".to_string()],
            ),
            (
                "gemini/gemini-z".to_string(),
                vec!["alias/alternative".to_string()],
            ),
        ]);
        assert_eq!(
            chain_for(&chains, "task", "google", "gemini-z", &[])
                .unwrap()
                .entries,
            vec!["role/winner".to_string()]
        );
        assert_eq!(
            chain_for(&chains, "unconfigured", "google", "gemini-z", &[])
                .unwrap()
                .entries,
            vec!["exact/winner".to_string()]
        );
    }

    #[test]
    fn equivalent_chain_keys_have_a_stable_tie_break() {
        for keys in [
            ["gemini/gemini-z", "GEMINI/GEMINI-Z"],
            ["GEMINI/GEMINI-Z", "gemini/gemini-z"],
        ] {
            let chains: HashMap<_, _> = keys
                .into_iter()
                .map(|key| (key.to_string(), vec![key.to_string()]))
                .collect();
            assert_eq!(
                chain_for(&chains, "task", "google", "gemini-z", &[])
                    .unwrap()
                    .entries,
                vec!["GEMINI/GEMINI-Z".to_string()]
            );
        }
    }

    #[test]
    fn explicit_empty_role_and_exact_chains_disable_inherited_fallback() {
        let mut chains = HashMap::from([
            ("task".to_string(), Vec::new()),
            ("google/gemini-z".to_string(), Vec::new()),
            (
                "gemini/gemini-z".to_string(),
                vec!["openai/gpt-y".to_string()],
            ),
        ]);
        assert!(
            chain_for(&chains, "task", "google", "gemini-z", &[])
                .unwrap()
                .entries
                .is_empty()
        );
        chains.remove("task");
        assert!(
            chain_for(&chains, "task", "google", "gemini-z", &[])
                .unwrap()
                .entries
                .is_empty()
        );
        chains.remove("google/gemini-z");
        assert_eq!(
            chain_for(&chains, "task", "google", "gemini-z", &[])
                .unwrap()
                .entries,
            vec!["openai/gpt-y".to_string()]
        );
    }

    #[test]
    fn child_policy_freezes_role_ownership_empty_opt_out_and_retry_controls() {
        let mut config = crate::config::Config {
            retry: Some(crate::config::RetrySettings {
                fallback_chains: Some(HashMap::from([
                    ("task".to_string(), vec![]),
                    ("default".to_string(), vec!["openai/default".to_string()]),
                    (
                        "openai/primary".to_string(),
                        vec!["openai/exact".to_string()],
                    ),
                ])),
                fallback_on: Some(FallbackOn::UsageLimit),
                max_failovers_per_turn: Some(2),
                failover_cooldown_secs: Some(17),
                ..Default::default()
            }),
            ..Default::default()
        };
        let task = ChildFallbackPolicy::capture(&config, crate::models::ModelRole::Task, &[]);
        assert!(
            task.chain("openai", "primary", &[])
                .unwrap()
                .entries
                .is_empty()
        );
        let smol = ChildFallbackPolicy::capture(&config, crate::models::ModelRole::Smol, &[]);
        assert_eq!(
            smol.chain("openai", "primary", &[]).unwrap().entries,
            vec!["openai/default"]
        );
        config
            .retry
            .as_mut()
            .unwrap()
            .fallback_chains
            .as_mut()
            .unwrap()
            .insert("task".to_string(), vec!["openai/later".to_string()]);
        assert!(
            task.chain("openai", "changed-by-prewalk", &[])
                .unwrap()
                .entries
                .is_empty()
        );
        let encoded = task.to_cli_arg().unwrap();
        let restored: ChildFallbackPolicy = encoded.parse().unwrap();
        let mut child_config = crate::config::Config::default();
        restored.apply_to_config(&mut child_config);
        assert_eq!(child_config.retry_fallback_on(), FallbackOn::UsageLimit);
        assert_eq!(child_config.max_failovers_per_turn(), 2);
        assert_eq!(child_config.failover_cooldown_secs(), 17);
        assert!(
            restored
                .chain("openai", "primary", &[])
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn child_policy_preserves_host_and_task_exclusions_after_explicit_selection() {
        let config = crate::config::Config {
            disabled_providers: Some(vec!["open-router".to_string()]),
            model_scope_overrides: Some(vec![
                crate::config::ModelScopeOverride {
                    path: "/host".to_string(),
                    enabled_models: None,
                    disabled_providers: Some(vec!["anthropic".to_string()]),
                },
                crate::config::ModelScopeOverride {
                    path: "/task".to_string(),
                    enabled_models: None,
                    disabled_providers: Some(vec!["google".to_string()]),
                },
            ]),
            ..Default::default()
        };
        let mut policy = ChildFallbackPolicy::capture(
            &config,
            crate::models::ModelRole::Task,
            &[
                std::path::Path::new("/host/project"),
                std::path::Path::new("/task/project"),
            ],
        );
        policy.use_default_role();
        for provider in ["openrouter", "anthropic", "gemini"] {
            assert!(!policy.allows_provider(provider), "{provider}");
        }
        assert!(policy.allows_provider("openai"));
        assert!(policy.chain("openai", "primary", &[]).is_none());
        assert!("{}".parse::<ChildFallbackPolicy>().is_err());
        assert!(
            " ".repeat(32 * 1024 + 1)
                .parse::<ChildFallbackPolicy>()
                .is_err()
        );
    }

    #[test]
    fn chain_policies_belong_to_declared_providers_in_either_catalog_order() {
        for (native_provider, declared_provider) in
            [("openrouter", "open-router"), ("google", "gemini")]
        {
            let native = crate::models::ad_hoc_model_entry(native_provider, "vendor/shared")
                .expect("native policy fixture");
            let mut declared = native.clone();
            declared.model.provider = declared_provider.to_string();
            declared.model.base_url = "https://declared.example.test/v1".to_string();
            // An unavailable declaration still owns its policy namespace.
            declared.api_key = None;
            for reverse in [false, true] {
                let mut catalog = vec![native.clone(), declared.clone()];
                if reverse {
                    catalog.reverse();
                }
                for (current, other) in [
                    (native_provider, declared_provider),
                    (declared_provider, native_provider),
                ] {
                    let mut chains = HashMap::from([(
                        format!("{other}/vendor/shared"),
                        vec!["wrong/policy".to_string()],
                    )]);
                    assert!(
                        chain_for(&chains, "task", current, "vendor/shared", &catalog).is_none(),
                        "{current} cannot borrow {other}'s policy (reverse={reverse})"
                    );
                    chains.insert(
                        format!(" {} / VENDOR/SHARED ", current.to_ascii_uppercase()),
                        vec!["own/policy".to_string()],
                    );
                    assert_eq!(
                        chain_for(&chains, "task", current, "vendor/shared", &catalog)
                            .expect("own normalized policy")
                            .entries,
                        vec!["own/policy".to_string()]
                    );
                    chains.insert(
                        format!("{current}/vendor/shared"),
                        vec!["exact/policy".to_string()],
                    );
                    assert_eq!(
                        chain_for(&chains, "task", current, "vendor/shared", &catalog)
                            .expect("exact policy takes precedence")
                            .entries,
                        vec!["exact/policy".to_string()]
                    );
                    chains.insert("task".to_string(), vec!["role/policy".to_string()]);
                    assert_eq!(
                        chain_for(&chains, "task", current, "vendor/shared", &catalog)
                            .expect("role policy takes precedence")
                            .entries,
                        vec!["role/policy".to_string()]
                    );
                }
            }
            // Declaring a different model still reserves the provider identity;
            // removing an unavailable model from the pool cannot grant its policy.
            declared.model.id = "vendor/other".to_string();
            let chains = HashMap::from([(
                format!("{native_provider}/vendor/shared"),
                vec!["native/policy".to_string()],
            )]);
            assert!(
                chain_for(
                    &chains,
                    "task",
                    declared_provider,
                    "vendor/shared",
                    &[native.clone(), declared],
                )
                .is_none()
            );
            assert_eq!(
                chain_for(
                    &chains,
                    "task",
                    declared_provider,
                    "vendor/shared",
                    &[native],
                )
                .expect("an undeclared native alias retains its policy")
                .entries,
                vec!["native/policy".to_string()]
            );
        }
    }

    #[test]
    fn cooldown_blocks_primary_until_elapsed() {
        let start = Instant::now();
        let mut tracker = CooldownTracker::new(60);
        assert!(tracker.should_use_primary(start));
        tracker.record_primary_failure(start);
        assert!(!tracker.should_use_primary(start + Duration::from_secs(59)));
        assert!(tracker.should_use_primary(start + Duration::from_secs(60)));
        tracker.record_primary_failure(start);
        tracker.reset();
        assert!(tracker.should_use_primary(start));
    }

    #[test]
    fn credential_ring_affinity_and_backoff() {
        let start = Instant::now();
        let keys = vec!["k1".to_string(), "k2".to_string(), "k3".to_string()];
        let mut ring = CredentialRing::new(keys, session_affinity_hash("sess-1")).unwrap();
        let first = ring.current_key(start).unwrap().to_string();
        // Affinity is stable for the same session id.
        let ring2 = CredentialRing::new(
            vec!["k1".to_string(), "k2".to_string(), "k3".to_string()],
            session_affinity_hash("sess-1"),
        )
        .unwrap();
        assert_eq!(ring2.current_key(start).unwrap(), first);

        // Rate-limit the current key: rotation moves to another key.
        ring.report_rate_limited(
            &first,
            start,
            Duration::from_secs(1),
            Duration::from_secs(60),
        );
        let next = ring.current_key(start).unwrap().to_string();
        assert_ne!(next, first);
        assert_eq!(ring.cooling_count(start), 1);

        // Backoff expiry restores the original key.
        let later = start + Duration::from_secs(2);
        assert_eq!(ring.current_key(later).unwrap(), first);

        // Rate-limit every key: no usable key remains.
        ring.report_rate_limited(
            &first,
            later,
            Duration::from_secs(60),
            Duration::from_secs(60),
        );
        ring.report_rate_limited(
            &next,
            later,
            Duration::from_secs(60),
            Duration::from_secs(60),
        );
        let third = ["k1", "k2", "k3"]
            .into_iter()
            .find(|k| k != &first && k != &next)
            .unwrap();
        ring.report_rate_limited(
            third,
            later,
            Duration::from_secs(60),
            Duration::from_secs(60),
        );
        assert!(ring.current_key(later).is_none());
    }

    #[test]
    fn credential_backoff_grows_after_expiry_and_stays_capped() {
        let mut ring = CredentialRing::new(vec!["primary".into(), "sibling".into()], 0)
            .expect("credential ring");
        let mut now = Instant::now();
        for seconds in [15, 30, 60, 120, 240, 300, 300] {
            let until = ring
                .report_rate_limited(
                    "primary",
                    now,
                    Duration::from_secs(15),
                    Duration::from_secs(300),
                )
                .expect("representable cooldown");
            assert_eq!(until.duration_since(now), Duration::from_secs(seconds));
            assert_eq!(ring.current_key(now), Some("sibling"));
            assert_eq!(
                ring.current_key(
                    until
                        .checked_sub(Duration::from_nanos(1))
                        .expect("the deadline is after the clock origin")
                ),
                Some("sibling")
            );
            assert_eq!(ring.current_key(until), Some("primary"));
            // Retrying an expired key is not proof it recovered. Its next
            // 429 must continue the same failure streak.
            now = until;
        }
    }

    #[test]
    fn credential_pool_retry_after_uses_the_first_expiring_key() {
        let now = Instant::now();
        let mut ring = CredentialRing::new(vec!["first".into(), "second".into()], 0).unwrap();
        assert_eq!(ring.next_usable_after(now), Duration::ZERO);
        ring.report_rate_limited(
            "first",
            now,
            Duration::from_secs(30),
            Duration::from_secs(300),
        );
        assert_eq!(ring.next_usable_after(now), Duration::ZERO);
        ring.report_rate_limited(
            "second",
            now,
            Duration::from_secs(15),
            Duration::from_secs(300),
        );
        assert_eq!(
            ring.next_usable_after(now + Duration::from_secs(5)),
            Duration::from_secs(10)
        );
        assert_eq!(
            ring.next_usable_after(now + Duration::from_secs(15)),
            Duration::ZERO
        );
        assert_eq!(
            ring.current_key(now + Duration::from_secs(15)),
            Some("second")
        );
    }

    #[test]
    fn credential_success_resets_only_its_key_and_rejects_stale_requests() {
        let start = Instant::now();
        let base = Duration::from_secs(15);
        let max = Duration::from_secs(300);
        let mut ring = CredentialRing::new(vec!["primary".into(), "sibling".into()], 0)
            .expect("credential ring");
        let _ = ring.report_rate_limited("primary", start, base, max);
        let _ = ring.report_rate_limited("sibling", start, base, max);
        let newer_failure = start + Duration::from_secs(2);
        let _ = ring.report_rate_limited("primary", newer_failure, base, max);
        assert!(!ring.report_success("primary", start + Duration::from_secs(1)));
        assert!(!ring.report_success("primary", newer_failure));
        assert_eq!(ring.cooling_count(newer_failure), 2);

        let successful_request = newer_failure + Duration::from_secs(1);
        assert!(ring.report_success("primary", successful_request));
        assert_eq!(ring.current_key(successful_request), Some("primary"));
        assert_eq!(ring.cooling_count(successful_request), 1);
        assert!(!ring.report_success("unknown", successful_request));
        assert_eq!(
            ring.report_rate_limited("primary", successful_request, base, max),
            Some(successful_request + base)
        );
        assert_eq!(
            ring.report_rate_limited("sibling", successful_request, base, max),
            Some(successful_request + Duration::from_secs(30))
        );
    }

    #[test]
    fn credential_backoff_saturates_without_releasing_extreme_deadlines() {
        let start = Instant::now();
        let max = Duration::from_secs(300);
        let mut ring = CredentialRing::new(vec!["primary".into(), "sibling".into()], 0)
            .expect("credential ring");
        for _ in 0..3 {
            assert_eq!(
                ring.report_rate_limited("primary", start, Duration::MAX, max),
                Some(start + max)
            );
        }
        // An elapsed-time cooldown remains effective even when an absolute
        // deadline cannot be represented by the platform's Instant type.
        let _ = ring.report_rate_limited("primary", start, Duration::MAX, Duration::MAX);
        let _ = ring.report_rate_limited("primary", start, Duration::MAX, Duration::MAX);
        assert_eq!(
            ring.current_key(start + Duration::from_hours(24)),
            Some("sibling")
        );
        assert!(ring.report_success("primary", start + Duration::from_secs(1)));
        assert_eq!(
            ring.current_key(start + Duration::from_secs(1)),
            Some("primary")
        );
    }

    #[test]
    fn credential_reconfiguration_preserves_surviving_failures_and_updates_affinity() {
        let start = Instant::now();
        let base = Duration::from_secs(15);
        let max = Duration::from_secs(300);
        let mut ring = CredentialRing::new(vec!["limited".into(), "revoked".into()], 0)
            .expect("credential ring");
        let _ = ring.report_rate_limited("limited", start, base, max);
        assert!(ring.reconfigure(vec!["new".into(), "limited".into()], 1));
        assert_eq!(ring.current_key(start), Some("new"));
        assert_eq!(ring.cooling_count(start), 1);
        assert_eq!(ring.report_rate_limited("revoked", start, base, max), None);
        let retry = start + base;
        assert_eq!(
            ring.report_rate_limited("limited", retry, base, max),
            Some(retry + Duration::from_secs(30))
        );
        assert_eq!(
            ring.report_rate_limited("new", retry, base, max),
            Some(retry + base)
        );

        let recovered = retry + Duration::from_secs(31);
        assert_eq!(ring.current_key(recovered), Some("limited"));
        assert!(ring.reconfigure(vec!["new".into(), "limited".into()], 0));
        assert_eq!(ring.current_key(recovered), Some("new"));
        assert!(!ring.reconfigure(Vec::new(), 0));
        assert_eq!(ring.current_key(recovered), Some("new"));
    }

    #[test]
    fn duplicate_credentials_cannot_escape_cooldown_or_erase_failure_history() {
        let start = Instant::now();
        let base = Duration::from_secs(15);
        let max = Duration::from_secs(300);
        let mut ring = CredentialRing::new(
            vec!["limited".into(), "limited".into(), "sibling".into()],
            0,
        )
        .expect("credential ring");
        assert_eq!(ring.current_key(start), Some("limited"));
        let _ = ring.report_rate_limited("limited", start, base, max);
        assert_eq!(ring.current_key(start), Some("sibling"));
        let _ = ring.report_rate_limited("sibling", start, base, max);
        assert!(ring.current_key(start).is_none());

        assert!(ring.reconfigure(
            vec![
                "limited".into(),
                "new".into(),
                "limited".into(),
                "new".into()
            ],
            0,
        ));
        assert_eq!(ring.current_key(start), Some("new"));
        assert_eq!(
            ring.report_rate_limited("limited", start, base, max),
            Some(start + Duration::from_secs(30))
        );
        let _ = ring.report_rate_limited("new", start, base, max);
        assert!(ring.current_key(start).is_none());

        let ring = CredentialRing::new(
            vec![
                "first".into(),
                "first".into(),
                "second".into(),
                "third".into(),
            ],
            2,
        )
        .expect("stable distinct order");
        assert_eq!(ring.current_key(start), Some("third"));
    }

    #[test]
    fn scope_override_longest_prefix_wins() {
        let overrides = vec![
            crate::config::ModelScopeOverride {
                path: "/repo".to_string(),
                enabled_models: None,
                disabled_providers: None,
            },
            crate::config::ModelScopeOverride {
                path: "/repo/a".to_string(),
                enabled_models: Some(vec!["openai/gpt-5.5".to_string()]),
                disabled_providers: None,
            },
        ];
        let winner = best_scope_override(&overrides, Path::new("/repo/a/sub")).unwrap();
        assert_eq!(winner.path, "/repo/a");
        assert!(best_scope_override(&overrides, Path::new("/elsewhere")).is_none());
    }

    #[test]
    fn provider_disable_checks_global_then_scope() {
        let disabled = vec!["anthropic".to_string()];
        assert!(provider_is_disabled(&disabled, None, "anthropic"));
        assert!(provider_is_disabled(&disabled, None, "ANTHROPIC")); // case-insensitive
        assert!(!provider_is_disabled(&disabled, None, "openai"));
        let scope = crate::config::ModelScopeOverride {
            path: "/repo".to_string(),
            enabled_models: None,
            disabled_providers: Some(vec!["openai".to_string()]),
        };
        assert!(provider_is_disabled(&disabled, Some(&scope), "openai"));
        assert!(provider_is_disabled(&disabled, Some(&scope), "anthropic"));
    }

    // -- cross-turn bookkeeping (bd-u2qv4) ---------------------------------

    fn primary(provider: &str, model_id: &str) -> FailoverPrimary {
        FailoverPrimary {
            provider: provider.to_string(),
            model_id: model_id.to_string(),
            requested_thinking_level: crate::model::ThinkingLevel::High,
        }
    }

    fn state_with_chain() -> FailoverState {
        let mut config = crate::config::Config::default();
        config.retry = Some(crate::config::RetrySettings {
            fallback_chains: Some(std::collections::HashMap::from([(
                "default".to_string(),
                vec!["openai/gpt-y".to_string()],
            )])),
            failover_cooldown_secs: Some(300),
            ..crate::config::RetrySettings::default()
        });
        FailoverState::new(&config)
    }

    #[test]
    fn a_second_hop_still_records_the_model_the_chain_started_from() {
        // bd-oqo03.1: a later hop moves away from a FALLBACK, and the identity
        // to return to is the primary, not the fallback being left.
        let mut state = state_with_chain();
        let now = Instant::now();
        state.record_swap(
            state.primary_for_swap(primary("anthropic", "claude-x")),
            ("openai".to_string(), "gpt-y".to_string()),
            now,
        );
        let second = state.primary_for_swap(primary("openai", "gpt-y"));
        assert_eq!(second, primary("anthropic", "claude-x"));
        state.record_swap(second, ("google".to_string(), "gemini-z".to_string()), now);
        assert_eq!(state.primary(), Some(&primary("anthropic", "claude-x")));
        assert_eq!(
            state.active(),
            Some(&("google".to_string(), "gemini-z".to_string()))
        );
    }

    #[test]
    fn the_primary_is_restorable_only_after_the_cooldown_elapses() {
        let mut state = state_with_chain();
        let now = Instant::now();
        assert!(
            !state.should_restore_primary(now),
            "nothing has failed over, so there is nothing to restore"
        );
        state.record_swap(
            primary("anthropic", "claude-x"),
            ("openai".to_string(), "gpt-y".to_string()),
            now,
        );
        assert!(!state.should_restore_primary(now));
        assert!(state.should_restore_primary(now + Duration::from_secs(301)));

        state.clear();
        assert_eq!(state.primary(), None);
        assert_eq!(state.chain_position(), 0);
        assert!(!state.should_restore_primary(now + Duration::from_secs(301)));
    }

    #[test]
    fn with_no_chain_configured_there_is_no_cooldown_and_nothing_to_restore() {
        let mut state = FailoverState::new(&crate::config::Config::default());
        let now = Instant::now();
        state.record_swap(
            primary("anthropic", "claude-x"),
            ("openai".to_string(), "gpt-y".to_string()),
            now,
        );
        assert!(
            !state.should_restore_primary(now + Duration::from_secs(100_000)),
            "with no chain there is nothing to fail over to and nothing to restore from"
        );
    }

    #[test]
    fn failover_state_reconstructs_from_session_with_cooldown_active() {
        use crate::session::{ModelChangeFailover, Session};
        let mut session = Session::in_memory();
        let now = chrono::Utc::now();
        // Cooldown deadline is 40 seconds in the future
        let deadline = (now + chrono::Duration::seconds(40))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let provenance = ModelChangeFailover {
            primary_provider: "anthropic".to_string(),
            primary_model_id: "claude-3-7-sonnet".to_string(),
            primary_thinking_level: Some("high".to_string()),
            fallback_provider: "openai".to_string(),
            fallback_model_id: "gpt-4o".to_string(),
            chain_position: Some(2),
            cooldown_deadline: Some(deadline),
            cooldown_secs: Some(60),
            lifecycle_id: Some("lifecycle-active-123".to_string()),
        };

        session.append_model_change_with_role_and_failover(
            "openai".to_string(),
            "gpt-4o".to_string(),
            Some("failover".to_string()),
            Some(provenance),
        );

        let state = FailoverState::reconstruct_from_session(&session, 60, now);
        assert_eq!(
            state.primary(),
            Some(&primary("anthropic", "claude-3-7-sonnet"))
        );
        assert_eq!(
            state.active(),
            Some(&("openai".to_string(), "gpt-4o".to_string()))
        );
        assert_eq!(state.chain_position(), 2);
        assert_eq!(state.lifecycle_id(), Some("lifecycle-active-123"));

        // Cooldown has 40s left: right now it should NOT restore
        let inst_now = Instant::now();
        assert!(!state.should_restore_primary(inst_now));
        // After 41s, it SHOULD restore
        assert!(state.should_restore_primary(inst_now + Duration::from_secs(41)));
    }

    #[test]
    fn failover_state_reconstructs_from_session_with_cooldown_elapsed() {
        use crate::session::{ModelChangeFailover, Session};
        let mut session = Session::in_memory();
        let now = chrono::Utc::now();
        // Cooldown deadline is in the past (10 seconds ago)
        let deadline = (now - chrono::Duration::seconds(10))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let provenance = ModelChangeFailover {
            primary_provider: "anthropic".to_string(),
            primary_model_id: "claude-3-7-sonnet".to_string(),
            primary_thinking_level: Some("high".to_string()),
            fallback_provider: "openai".to_string(),
            fallback_model_id: "gpt-4o".to_string(),
            chain_position: Some(1),
            cooldown_deadline: Some(deadline),
            cooldown_secs: Some(300),
            lifecycle_id: Some("lifecycle-elapsed-456".to_string()),
        };

        session.append_model_change_with_role_and_failover(
            "openai".to_string(),
            "gpt-4o".to_string(),
            Some("failover".to_string()),
            Some(provenance),
        );

        let state = FailoverState::reconstruct_from_session(&session, 300, now);
        assert_eq!(
            state.primary(),
            Some(&primary("anthropic", "claude-3-7-sonnet"))
        );
        assert_eq!(
            state.active(),
            Some(&("openai".to_string(), "gpt-4o".to_string()))
        );
        assert_eq!(state.lifecycle_id(), Some("lifecycle-elapsed-456"));
        // Cooldown already elapsed: should restore immediately!
        assert!(state.should_restore_primary(Instant::now()));
    }

    #[test]
    fn failover_state_reconstruct_returns_clean_state_when_restored_or_explicitly_changed() {
        use crate::session::{ModelChangeFailover, Session};
        let mut session = Session::in_memory();
        let now = chrono::Utc::now();

        // 1. Unrestored failover
        let provenance = ModelChangeFailover {
            primary_provider: "anthropic".to_string(),
            primary_model_id: "claude-3-7-sonnet".to_string(),
            primary_thinking_level: None,
            fallback_provider: "openai".to_string(),
            fallback_model_id: "gpt-4o".to_string(),
            chain_position: Some(1),
            cooldown_deadline: None,
            cooldown_secs: Some(0),
            lifecycle_id: None,
        };
        session.append_model_change_with_role_and_failover(
            "openai".to_string(),
            "gpt-4o".to_string(),
            Some("failover".to_string()),
            Some(provenance),
        );

        // 2. Primary restored
        session.append_model_change_with_role(
            "anthropic".to_string(),
            "claude-3-7-sonnet".to_string(),
            Some("primary_restore".to_string()),
        );

        let state = FailoverState::reconstruct_from_session(&session, 300, now);
        assert_eq!(
            state.primary(),
            None,
            "restored session must not reconstruct failover primary"
        );
        assert_eq!(state.active(), None);

        // 3. Re-failover then explicit user model change
        session.append_model_change_with_role_and_failover(
            "openai".to_string(),
            "gpt-4o".to_string(),
            Some("failover".to_string()),
            Some(ModelChangeFailover {
                primary_provider: "anthropic".to_string(),
                primary_model_id: "claude-3-7-sonnet".to_string(),
                primary_thinking_level: None,
                fallback_provider: "openai".to_string(),
                fallback_model_id: "gpt-4o".to_string(),
                chain_position: Some(1),
                cooldown_deadline: None,
                cooldown_secs: Some(0),
                lifecycle_id: None,
            }),
        );
        // Explicit change (role None)
        session.append_model_change("cohere".to_string(), "command-r".to_string());

        let state2 = FailoverState::reconstruct_from_session(&session, 300, now);
        assert_eq!(
            state2.primary(),
            None,
            "explicit model change must supersede failover primary"
        );
        assert_eq!(state2.active(), None);
    }

    // -- shared chain walk (bd-u2qv4) --------------------------------------

    fn chain(specs: &[&str]) -> FailoverChain {
        FailoverChain {
            entries: specs.iter().map(|spec| (*spec).to_string()).collect(),
        }
    }

    #[test]
    fn the_walk_skips_the_live_model_and_earlier_duplicates() {
        let chain = chain(&[
            "anthropic/claude-x", // the live model: a no-op swap
            "openai/gpt-y",
            "OpenAI/GPT-Y", // duplicate of the previous, case-insensitively
            "google/gemini-z",
        ]);
        let mut walk = FailoverWalk::new(&chain, 0, "anthropic", "claude-x");
        assert_eq!(walk.next_spec(&[]), Some((1, "openai/gpt-y")));
        assert_eq!(walk.next_spec(&[]), Some((3, "google/gemini-z")));
        assert_eq!(walk.next_spec(&[]), None);
        assert_eq!(walk.position(), 4);
    }

    #[test]
    fn the_walk_skips_alias_duplicates_after_intervening_models() {
        let chain = chain(&[
            "google/gemini-z",
            "openai/gpt-y",
            " GEMINI / GEMINI-Z ",
            "google/gemini-next",
        ]);
        let mut walk = FailoverWalk::new(&chain, 0, "anthropic", "claude-x");
        assert_eq!(walk.next_spec(&[]), Some((0, "google/gemini-z")));
        assert_eq!(walk.next_spec(&[]), Some((1, "openai/gpt-y")));
        assert_eq!(walk.next_spec(&[]), Some((3, "google/gemini-next")));
        assert_eq!(walk.next_spec(&[]), None);
        assert_eq!(walk.position(), 4);
    }

    #[test]
    fn a_resumed_walk_does_not_revisit_an_earlier_provider_alias() {
        let chain = chain(&[
            "gemini/gemini-z",
            "openai/gpt-y",
            "google/gemini-z",
            "anthropic/claude-x",
        ]);
        let mut walk = FailoverWalk::new(&chain, 2, "openai", "gpt-y");
        assert_eq!(walk.next_spec(&[]), Some((3, "anthropic/claude-x")));
        assert_eq!(walk.position(), 4);
        assert_eq!(walk.next_spec(&[]), None);
    }

    #[test]
    fn identity_matching_keeps_distinct_provider_routes_and_nested_models() {
        let chain = chain(&[
            "google/gemini-z",
            "google-gemini-cli/gemini-z",
            "openrouter/anthropic/claude-x",
            "anthropic/claude-x",
            " OPENROUTER / anthropic/CLAUDE-X ",
        ]);
        let mut walk = FailoverWalk::new(&chain, 0, "openai", "gpt-y");
        for (index, spec) in chain.entries[..4].iter().enumerate() {
            assert_eq!(walk.next_spec(&[]), Some((index, spec.as_str())));
        }
        assert_eq!(walk.next_spec(&[]), None);
        assert_eq!(walk.position(), 5);
    }

    #[test]
    fn the_yielded_index_is_the_entry_not_the_resume_point() {
        // bd-oqo03: reporting the post-advance cursor as the chain index is
        // off by one, and that index is what reaches the failover event.
        let chain = chain(&["openai/gpt-y", "google/gemini-z"]);
        let mut walk = FailoverWalk::new(&chain, 0, "anthropic", "claude-x");
        let (index, spec) = walk.next_spec(&[]).expect("first candidate");
        assert_eq!((index, spec), (0, "openai/gpt-y"));
        assert_eq!(
            walk.position(),
            1,
            "the resume point is one past the entry just yielded"
        );
    }

    #[test]
    fn a_resumed_walk_continues_past_the_persisted_position() {
        // bd-oqo03.1: `position` is durable across turns, so a per-turn cap of
        // one must still reach entry two on the next turn.
        let chain = chain(&["openai/gpt-y", "google/gemini-z"]);
        let mut walk = FailoverWalk::new(&chain, 1, "anthropic", "claude-x");
        assert_eq!(walk.next_spec(&[]), Some((1, "google/gemini-z")));
        assert_eq!(walk.next_spec(&[]), None);
    }

    #[test]
    fn a_malformed_spec_is_yielded_for_the_caller_to_reject() {
        // Resolution, credentials and provider construction stay with the
        // caller; the walk only decides what is worth looking at.
        let chain = chain(&["not-a-spec", "openai/gpt-y"]);
        let mut walk = FailoverWalk::new(&chain, 0, "anthropic", "claude-x");
        assert_eq!(walk.next_spec(&[]), Some((0, "not-a-spec")));
        assert!(resolve_chain_spec("not-a-spec", &[]).is_none());
        assert_eq!(walk.next_spec(&[]), Some((1, "openai/gpt-y")));
    }

    #[test]
    fn an_unconfigured_but_well_formed_spec_resolves_ad_hoc() {
        let resolved = resolve_chain_spec("openai/gpt-y", &[]);
        let entry = resolved.expect("a well-formed spec resolves even when unconfigured");
        assert!(crate::provider_metadata::provider_ids_match(
            &entry.model.provider,
            "openai"
        ));
        assert!(entry.model.id.eq_ignore_ascii_case("gpt-y"));
    }

    #[test]
    fn fallback_effort_suffixes_respect_literal_ids_and_skip_duplicate_models() {
        let (entry, thinking) = resolve_chain_selection("openai/gpt-y:low", &[]).unwrap();
        assert_eq!(entry.model.id, "gpt-y");
        assert_eq!(thinking, Some(crate::model::ThinkingLevel::Low));
        let literal = crate::models::ad_hoc_model_entry("openai", "gpt-y:high").unwrap();
        let (selected, thinking) =
            resolve_chain_selection("openai/gpt-y:high", &[literal]).unwrap();
        assert_eq!(selected.model.id, "gpt-y:high");
        assert_eq!(thinking, None);
        let chain = chain(&[
            "openai/current:high",
            "openai/gpt-y:low",
            "openai/gpt-y:high",
            "openai/gpt-z",
        ]);
        let mut walk = FailoverWalk::new(&chain, 0, "openai", "current");
        assert_eq!(walk.next_spec(&[]), Some((1, "openai/gpt-y:low")));
        assert_eq!(walk.next_spec(&[]), Some((3, "openai/gpt-z")));
        assert_eq!(walk.next_spec(&[]), None);
    }

    #[test]
    fn chain_resolution_keeps_declared_provider_routes_in_either_catalog_order() {
        let mut native = crate::models::ad_hoc_model_entry("openrouter", "vendor/shared")
            .expect("native model fixture");
        native.api_key = Some("native-fixture-key".to_string());
        let mut custom = native.clone();
        custom.model.provider = "open-router".to_string();
        custom.model.base_url = "https://declared.example.test/v1".to_string();
        custom.api_key = Some("declared-fixture-key".to_string());
        custom
            .headers
            .insert("x-route".to_string(), "declared".to_string());
        let mut unlisted = native.clone();
        unlisted.model.id = "vendor/unlisted".to_string();
        for reverse in [false, true] {
            let mut catalog = vec![native.clone(), unlisted.clone(), custom.clone()];
            if reverse {
                catalog.reverse();
            }
            let entry = resolve_chain_spec("open-router/vendor/shared", &catalog)
                .expect("declared failover destination");
            assert_eq!(entry.model.provider, "open-router");
            assert_eq!(entry.model.id, "vendor/shared");
            assert_eq!(entry.model.base_url, custom.model.base_url);
            assert_eq!(entry.api_key, custom.api_key);
            assert_eq!(entry.headers, custom.headers);
            assert!(resolve_chain_spec("open-router/vendor/unlisted", &catalog).is_none());
        }
        let alias = resolve_chain_spec("open-router/vendor/shared", &[native])
            .expect("undeclared alias remains supported");
        assert_eq!(alias.model.provider, "openrouter");
    }

    // -- shared retry policy (bd-u2qv4) ------------------------------------

    fn errored_message(
        error_message: Option<&str>,
        input_tokens: u64,
    ) -> crate::model::AssistantMessage {
        crate::model::AssistantMessage {
            content: Vec::new(),
            api: "test".to_string(),
            provider: "test".to_string(),
            model: "test".to_string(),
            usage: crate::model::Usage {
                input: input_tokens,
                ..crate::model::Usage::default()
            },
            stop_reason: crate::model::StopReason::Error,
            stop_details: None,
            error_message: error_message.map(str::to_string),
            timestamp: 0,
        }
    }

    #[test]
    fn retry_delay_doubles_from_base_and_caps() {
        assert_eq!(retry_delay_ms(500, 8_000, 0), 500);
        assert_eq!(retry_delay_ms(500, 8_000, 1), 500);
        assert_eq!(retry_delay_ms(500, 8_000, 2), 1_000);
        assert_eq!(retry_delay_ms(500, 8_000, 3), 2_000);
        assert_eq!(retry_delay_ms(500, 8_000, 4), 4_000);
        assert_eq!(retry_delay_ms(500, 8_000, 5), 8_000);
        // Saturates at the cap instead of overflowing the shift.
        assert_eq!(retry_delay_ms(500, 8_000, 30), 8_000);
        assert_eq!(retry_delay_ms(500, 8_000, u32::MAX), 8_000);
    }

    #[test]
    fn session_persistence_marker_is_recognized_after_a_display_prefix() {
        let flattened = format!(
            "Session error: {} could not write session",
            crate::error::Error::SESSION_PERSISTENCE_PREFIX
        );
        assert!(marks_session_persistence(&flattened));
        assert!(!marks_session_persistence("429 rate limit exceeded"));
    }

    #[test]
    fn only_errored_turns_are_retryable() {
        let mut ok = errored_message(None, 0);
        ok.stop_reason = crate::model::StopReason::Stop;
        assert!(!error_result_is_retryable(&ok, None));

        let mut aborted = errored_message(Some("connection reset by peer"), 0);
        aborted.stop_reason = crate::model::StopReason::Aborted;
        assert!(!error_result_is_retryable(&aborted, None));

        assert!(error_result_is_retryable(
            &errored_message(Some("connection reset by peer"), 0),
            None
        ));
    }

    #[test]
    fn a_session_persistence_turn_is_never_retryable_however_transient_it_reads() {
        // The prose alone would classify as retryable; the marker must win,
        // because repeating the turn could repeat side effects already made
        // against a session whose durable record is missing (bd-8188r).
        let text = format!(
            "{} connection reset by peer",
            crate::error::Error::SESSION_PERSISTENCE_PREFIX
        );
        assert!(crate::error::is_retryable_error(
            "connection reset by peer",
            None,
            None
        ));
        assert!(!error_result_is_retryable(
            &errored_message(Some(&text), 0),
            None
        ));
    }

    #[test]
    fn a_context_overflow_is_never_retryable_when_the_window_is_supplied() {
        // The drift this policy exists to remove: RPC supplies the active
        // model's context window here and print mode passes None. It only
        // changes the verdict for a SILENT overflow, where the prose reads
        // transient and input tokens > window is the only evidence — see
        // a_silent_context_overflow_stops_all_reentry_once_the_window_is_known.
        let overflow = errored_message(Some("prompt is too long: 250000 tokens > 200000"), 250_000);
        assert!(!error_result_is_retryable(&overflow, Some(200_000)));
    }

    // -- the decision itself (bd-u2qv4) ------------------------------------

    fn policy() -> RetryPolicy {
        RetryPolicy {
            model_fallback: true,
            fallback_on: FallbackOn::Any,
            max_retries: 2,
            max_failovers_per_turn: 1,
            base_delay_ms: 500,
            max_delay_ms: 8_000,
        }
    }

    fn progress(retry_count: u32, failovers_this_turn: u32) -> TurnProgress {
        TurnProgress {
            retry_count,
            failovers_this_turn,
            stream_can_retry: true,
        }
    }

    #[test]
    fn a_policy_is_read_from_config_and_absent_when_retry_is_disabled() {
        let settings = |enabled: bool| crate::config::Config {
            retry: Some(crate::config::RetrySettings {
                enabled: Some(enabled),
                model_fallback: Some(false),
                fallback_on: Some(FallbackOn::UsageLimit),
                max_retries: Some(4),
                base_delay_ms: Some(250),
                max_delay_ms: Some(9_000),
                max_failovers_per_turn: Some(2),
                ..crate::config::RetrySettings::default()
            }),
            ..crate::config::Config::default()
        };

        let policy = RetryPolicy::from_config(&settings(true)).expect("retry enabled");
        assert_eq!(policy.max_retries, 4);
        assert_eq!(policy.base_delay_ms, 250);
        assert_eq!(policy.max_delay_ms, 9_000);
        assert_eq!(policy.max_failovers_per_turn, 2);
        assert!(!policy.model_fallback);
        assert_eq!(policy.fallback_on, FallbackOn::UsageLimit);

        // "off" must mean off. A surface that substituted a default here would
        // re-enter the provider on behalf of a user who said not to.
        assert!(RetryPolicy::from_config(&settings(false)).is_none());
    }

    #[test]
    fn a_clean_turn_finishes_successfully() {
        let mut message = errored_message(None, 0);
        message.stop_reason = crate::model::StopReason::Stop;
        assert_eq!(
            decide(
                TurnOutcome::Completed(&message),
                &progress(0, 0),
                &policy(),
                None
            ),
            TurnDecision::Finish { success: true }
        );
    }

    #[test]
    fn fallback_filters_distinguish_account_exhaustion_from_transient_throttles() {
        let cases = [
            ("HTTP 429: insufficient_quota", true),
            ("HTTP 400: usage_limit_reached", true),
            ("HTTP 400: quota exhausted", true),
            ("HTTP 402: credit balance is too low", true),
            ("HTTP 402", true),
            ("usage_limit_reached: your weekly limit is exhausted", true),
            ("HTTP 429: quota will reset tomorrow", true),
            ("HTTP 429", true),
            ("HTTP 429: rate limit exceeded", false),
            ("HTTP 429: requests per minute quota exceeded", false),
            ("HTTP 429: tpm exhausted (quota_exceeded)", false),
            ("HTTP 429: concurrent requests quota exceeded", false),
            ("HTTP 503: service unavailable", false),
            ("connection reset by peer", false),
        ];
        for (text, usage_limit) in cases {
            let message = errored_message(Some(text), 0);
            let error = crate::error::Error::api(text);
            for (filter, allowed) in [
                (FallbackOn::Any, true),
                (FallbackOn::UsageLimit, usage_limit),
                (FallbackOn::ExceptUsageLimit, !usage_limit),
            ] {
                let policy = RetryPolicy {
                    fallback_on: filter,
                    ..policy()
                };
                for outcome in [
                    TurnOutcome::Completed(&message),
                    TurnOutcome::Failed(&error),
                ] {
                    assert_eq!(
                        decide(outcome, &progress(2, 0), &policy, None),
                        if allowed {
                            TurnDecision::FailOver
                        } else {
                            TurnDecision::Finish { success: false }
                        },
                        "{filter:?}: {text}",
                    );
                }
            }
        }
    }

    #[test]
    fn provider_wrapped_errors_are_classified_by_their_body() {
        let gemini = |quota_id: &str| {
            format!(
                "Gemini API error (HTTP 429): {{\"error\":{{\"code\":429,\"message\":\"You exceeded your current quota, please check your plan and billing details.\\n* Quota exceeded for metric: generativelanguage.googleapis.com/generate_content_free_tier_requests, limit: 10\\nPlease retry in 43.7s.\",\"status\":\"RESOURCE_EXHAUSTED\",\"details\":[{{\"@type\":\"type.googleapis.com/google.rpc.QuotaFailure\",\"violations\":[{{\"quotaId\":\"{quota_id}\"}}]}}]}}}}"
            )
        };
        for (provider, message, usage_limit) in [
            (
                "anthropic",
                "Anthropic API error (HTTP 429): ".to_string(),
                true,
            ),
            (
                "azure-openai",
                "Azure OpenAI API error (HTTP 402): {\"error\":{\"message\":\"\"}}".to_string(),
                true,
            ),
            (
                "openai",
                "OpenAI API error (HTTP 429): Rate limit reached for requests".to_string(),
                false,
            ),
            (
                "google",
                gemini("GenerateRequestsPerMinutePerProjectPerModel-FreeTier"),
                false,
            ),
            (
                "google",
                gemini("GenerateRequestsPerDayPerProjectPerModel-FreeTier"),
                true,
            ),
        ] {
            let error = crate::error::Error::provider(provider, message.as_str()).to_string();
            for text in [error.as_str(), message.as_str()] {
                assert_eq!(FallbackOn::UsageLimit.allows(text), usage_limit, "{text}");
                assert_eq!(
                    FallbackOn::ExceptUsageLimit.allows(text),
                    !usage_limit,
                    "{text}"
                );
            }
        }
        // A status-only 402 is billing exhaustion and must reach the chain.
        let error = crate::error::Error::provider("anthropic", "Anthropic API error (HTTP 402): ");
        assert_eq!(
            classify_failover(&error.to_string()),
            Some(FailoverClass::Quota)
        );
    }

    #[test]
    fn usage_limit_labels_cannot_override_invalid_request_responses() {
        for text in [
            "HTTP 400: invalid request parameter usage_limit",
            "HTTP 400: invalid daily limit parameter",
            "HTTP 404: model usage_limit does not exist",
            "HTTP 422: unsupported subscription limit argument",
        ] {
            let message = errored_message(Some(text), 0);
            let error = crate::error::Error::api(text);
            assert_eq!(classify_failover(text), None, "{text}");
            for filter in [
                FallbackOn::Any,
                FallbackOn::UsageLimit,
                FallbackOn::ExceptUsageLimit,
            ] {
                let policy = RetryPolicy {
                    fallback_on: filter,
                    ..policy()
                };
                for state in [progress(0, 0), progress(2, 0)] {
                    for outcome in [
                        TurnOutcome::Completed(&message),
                        TurnOutcome::Failed(&error),
                    ] {
                        assert_eq!(
                            decide(outcome, &state, &policy, None),
                            TurnDecision::Finish { success: false },
                            "{filter:?}: {text}",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn disabling_model_fallback_preserves_same_provider_retries() {
        let message = errored_message(Some("503 service unavailable"), 0);
        let disabled = RetryPolicy {
            model_fallback: false,
            ..policy()
        };
        assert!(matches!(
            decide(
                TurnOutcome::Completed(&message),
                &progress(0, 0),
                &disabled,
                None
            ),
            TurnDecision::Retry { attempt: 1, .. }
        ));
        assert_eq!(
            decide(
                TurnOutcome::Completed(&message),
                &progress(2, 0),
                &disabled,
                None
            ),
            TurnDecision::Finish { success: false }
        );
        let filtered = RetryPolicy {
            fallback_on: FallbackOn::UsageLimit,
            ..policy()
        };
        assert!(matches!(
            decide(
                TurnOutcome::Completed(&message),
                &progress(0, 0),
                &filtered,
                None
            ),
            TurnDecision::Retry { attempt: 1, .. }
        ));
    }

    #[test]
    fn no_fallback_filter_can_admit_authentication_context_or_durability_failures() {
        for filter in [
            FallbackOn::Any,
            FallbackOn::UsageLimit,
            FallbackOn::ExceptUsageLimit,
        ] {
            let policy = RetryPolicy {
                fallback_on: filter,
                ..policy()
            };
            let persistence = format!(
                "{}quota exceeded",
                crate::error::Error::SESSION_PERSISTENCE_PREFIX
            );
            for text in [
                "HTTP 401: insufficient_quota",
                "HTTP 403: quota exceeded",
                "context window exceeded",
                persistence.as_str(),
            ] {
                let message = errored_message(Some(text), 0);
                let error = crate::error::Error::api(text);
                for outcome in [
                    TurnOutcome::Completed(&message),
                    TurnOutcome::Failed(&error),
                ] {
                    assert!(
                        !matches!(
                            decide(outcome, &progress(2, 0), &policy, None),
                            TurnDecision::FailOver
                        ),
                        "{filter:?}: {text}",
                    );
                }
            }
        }
    }

    #[test]
    fn an_abort_is_terminal_and_never_walks_the_chain() {
        // The user asked for this; retrying or failing over would re-enter a
        // provider they just stopped.
        let mut message = errored_message(Some("529 overloaded"), 0);
        message.stop_reason = crate::model::StopReason::Aborted;
        assert_eq!(
            decide(
                TurnOutcome::Completed(&message),
                &progress(0, 0),
                &policy(),
                None
            ),
            TurnDecision::Terminal(TerminalReason::Aborted)
        );
    }

    #[test]
    fn a_transient_error_retries_then_fails_over_then_finishes() {
        let message = errored_message(Some("503 service unavailable"), 0);
        let p = policy();
        assert_eq!(
            decide(TurnOutcome::Completed(&message), &progress(0, 0), &p, None),
            TurnDecision::Retry {
                attempt: 1,
                delay_ms: 500
            }
        );
        assert_eq!(
            decide(TurnOutcome::Completed(&message), &progress(1, 0), &p, None),
            TurnDecision::Retry {
                attempt: 2,
                delay_ms: 1_000
            }
        );
        // Retry budget spent: the chain is next, not the error.
        assert_eq!(
            decide(TurnOutcome::Completed(&message), &progress(2, 0), &p, None),
            TurnDecision::FailOver
        );
        // Failover budget spent too: now the error surfaces.
        assert_eq!(
            decide(TurnOutcome::Completed(&message), &progress(2, 1), &p, None),
            TurnDecision::Finish { success: false }
        );
    }

    #[test]
    fn a_surface_that_has_already_shown_output_cannot_reenter_another_provider() {
        // A model swap resumes the incomplete request too. It cannot retract
        // bytes already emitted by a text-only surface, so it must respect
        // the same re-entry boundary as a same-provider retry.
        let message = errored_message(Some("503 service unavailable"), 0);
        let mut stalled = progress(0, 0);
        stalled.stream_can_retry = false;
        assert_eq!(
            decide(TurnOutcome::Completed(&message), &stalled, &policy(), None),
            TurnDecision::Finish { success: false }
        );
    }

    #[test]
    fn session_persistence_is_terminal_on_both_outcome_shapes() {
        let text = format!(
            "{} connection reset by peer",
            crate::error::Error::SESSION_PERSISTENCE_PREFIX
        );
        let message = errored_message(Some(&text), 0);
        assert_eq!(
            decide(
                TurnOutcome::Completed(&message),
                &progress(0, 0),
                &policy(),
                None
            ),
            TurnDecision::Terminal(TerminalReason::SessionPersistence)
        );
        let error = crate::error::Error::session_persistence("write failed");
        assert_eq!(
            decide(
                TurnOutcome::Failed(&error),
                &progress(0, 0),
                &policy(),
                None
            ),
            TurnDecision::Terminal(TerminalReason::SessionPersistence)
        );
    }

    #[test]
    fn a_loud_auth_error_finishes_rather_than_failing_over_into_another_one() {
        // Refusal belongs to the shared decision, not only the caller's walk:
        // no surface may retry or open a failover lifecycle for bad credentials.
        let error = crate::error::Error::Api("401 unauthorized: invalid api key".to_string());
        assert_eq!(
            decide(
                TurnOutcome::Failed(&error),
                &progress(0, 0),
                &policy(),
                None
            ),
            TurnDecision::Finish { success: false }
        );
        assert_eq!(classify_failover(&error.to_string()), None);
    }

    #[test]
    fn a_failed_abort_is_terminal_with_any_remaining_budget() {
        let error = crate::error::Error::Aborted;
        assert!(!call_error_is_retryable(&error));
        for state in [progress(0, 0), progress(2, 0), progress(2, 1)] {
            assert_eq!(
                decide(TurnOutcome::Failed(&error), &state, &policy(), None),
                TurnDecision::Terminal(TerminalReason::Aborted)
            );
        }
    }

    #[test]
    fn local_errors_cannot_reenter_the_provider_due_to_their_prose() {
        use crate::error::Error;

        let errors = [
            Error::auth("429 quota exceeded"),
            Error::config("503 service unavailable"),
            Error::validation("connection reset by peer"),
            Error::tool("bash", "500 internal server error"),
            Error::extension("fetch failed"),
            Error::session("500 session write failed"),
            Error::SessionNotFound {
                path: "/sessions/500.jsonl".to_string(),
            },
            Error::Json(Box::new(serde_json::from_str::<bool>("503").unwrap_err())),
            Error::Sqlite(Box::new(fsqlite::FrankenError::Busy)),
        ];
        for error in &errors {
            assert!(!call_error_is_retryable(error), "{error}");
            for state in [progress(0, 0), progress(2, 0)] {
                assert_eq!(
                    decide(TurnOutcome::Failed(error), &state, &policy(), None),
                    TurnDecision::Finish { success: false },
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn auth_statuses_do_not_match_inside_request_ids_or_durations() {
        for detail in [
            "request=req401abcdef",
            "request=4037",
            "elapsed=1403ms",
            "trace=x_401_y",
        ] {
            let text = format!("503 service unavailable: {detail}");
            assert_eq!(classify_failover(&text), Some(FailoverClass::Overload));
            let message = errored_message(Some(&text), 0);
            let error = crate::error::Error::api(text);
            assert!(error_result_is_retryable(&message, None));
            assert!(call_error_is_retryable(&error));
            for outcome in [
                TurnOutcome::Completed(&message),
                TurnOutcome::Failed(&error),
            ] {
                assert_eq!(
                    decide(outcome, &progress(0, 0), &policy(), None),
                    TurnDecision::Retry {
                        attempt: 1,
                        delay_ms: 500
                    }
                );
            }
        }
    }

    #[test]
    fn explicit_response_status_outweighs_unlabelled_diagnostic_numbers() {
        for text in [
            "HTTP 503: service unavailable; request_id=401",
            "API error (status code: 503): upstream overloaded; attempt=403",
        ] {
            assert_eq!(classify_failover(text), Some(FailoverClass::Overload));
            let error = crate::error::Error::api(text);
            let message = errored_message(Some(text), 0);
            assert!(call_error_is_retryable(&error));
            assert!(error_result_is_retryable(&message, None));
        }
        // Explicit credential wording still wins over an outer 503 wrapper.
        assert_eq!(
            classify_failover("HTTP 503: invalid_api_key; retry delay"),
            None
        );
    }

    #[test]
    fn authentication_status_codes_support_provider_wire_spellings() {
        for status in [
            "401",
            "403",
            "HTTP401",
            "http: 403",
            "status code = 401",
            "{\"status\":403}",
        ] {
            let text = format!("{status}: 429 retry delay");
            assert_eq!(classify_failover(&text), None, "{text}");
            let error = crate::error::Error::api(text.clone());
            let message = errored_message(Some(&text), 0);
            assert!(!call_error_is_retryable(&error), "{text}");
            assert!(!error_result_is_retryable(&message, None), "{text}");
            assert_eq!(
                decide(
                    TurnOutcome::Failed(&error),
                    &progress(0, 0),
                    &policy(),
                    None
                ),
                TurnDecision::Finish { success: false },
                "{text}"
            );
        }
    }

    #[test]
    fn auth_refusal_wins_over_transient_words_on_both_outcome_shapes() {
        for text in [
            "401 unauthorized: 429 rate limit exceeded",
            "403 forbidden: service unavailable",
            "authentication_error: 503 overloaded",
            "invalid_api_key: connection reset by peer",
            "expired token: 500 server error",
            "invalid_token: upstream connect error",
            "permission_denied: 429 quota exceeded",
        ] {
            // Without the refusal guard, each message would spend the budget.
            assert!(crate::error::is_retryable_error(text, None, None), "{text}");
            assert_eq!(classify_failover(text), None, "{text}");
            let message = errored_message(Some(text), 0);
            assert!(!error_result_is_retryable(&message, None), "{text}");
            let error = crate::error::Error::api(text);
            assert!(!call_error_is_retryable(&error), "{text}");
            for outcome in [
                TurnOutcome::Completed(&message),
                TurnOutcome::Failed(&error),
            ] {
                assert_eq!(
                    decide(outcome, &progress(0, 0), &policy(), None),
                    TurnDecision::Finish { success: false },
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn repackaged_persistence_markers_remain_terminal_everywhere() {
        use crate::error::Error;

        for detail in [
            "503 connection reset by peer",
            "401 unauthorized: 429 quota",
        ] {
            let flattened = Error::session_persistence(detail).to_string();
            let errors = [
                Error::api(flattened.clone()),
                Error::provider("test", flattened.clone()),
                Error::session(format!("while committing turn: {flattened}")),
                Error::Io(Box::new(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    flattened.clone(),
                ))),
            ];
            assert_eq!(classify_failover(&flattened), None);
            for error in &errors {
                // None retains the original typed Session(prefix...) shape.
                assert!(!error.is_session_persistence());
                assert!(!call_error_is_retryable(error), "{error}");
                assert_eq!(classify_failover(&error.to_string()), None);
                assert_eq!(
                    decide(TurnOutcome::Failed(error), &progress(0, 0), &policy(), None),
                    TurnDecision::Terminal(TerminalReason::SessionPersistence),
                    "{error}"
                );
            }
            let message = errored_message(Some(&flattened), 0);
            assert!(!error_result_is_retryable(&message, None));
            assert_eq!(
                decide(
                    TurnOutcome::Completed(&message),
                    &progress(0, 0),
                    &policy(),
                    None
                ),
                TurnDecision::Terminal(TerminalReason::SessionPersistence)
            );
        }
    }

    #[test]
    fn explicit_context_overflow_is_not_failover_even_with_transient_statuses() {
        for text in [
            "503 service unavailable: prompt is too long",
            "429 rate limit: context_length_exceeded",
            "500 server error: too many tokens",
        ] {
            assert_eq!(classify_failover(text), None, "{text}");
            assert!(!error_result_is_retryable(
                &errored_message(Some(text), 0),
                None
            ));
        }
    }

    #[test]
    fn typed_transport_drops_still_retry_and_respect_both_budgets() {
        for kind in [
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionAborted,
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::NotConnected,
            std::io::ErrorKind::TimedOut,
        ] {
            // Deliberately no transient substring: the typed kind must decide.
            let error = crate::error::Error::Io(Box::new(std::io::Error::new(kind, "wire")));
            assert!(call_error_is_retryable(&error), "{kind:?}");
            assert_eq!(classify_failover(&error.to_string()), None, "{kind:?}");
            assert_eq!(
                classify_call_failover(&error),
                Some(FailoverClass::Transient),
                "{kind:?}"
            );
            assert_eq!(
                decide(
                    TurnOutcome::Failed(&error),
                    &progress(0, 0),
                    &policy(),
                    None
                ),
                TurnDecision::Retry {
                    attempt: 1,
                    delay_ms: 500
                },
                "{kind:?}"
            );
            assert_eq!(
                decide(
                    TurnOutcome::Failed(&error),
                    &progress(2, 0),
                    &policy(),
                    None
                ),
                TurnDecision::FailOver,
                "{kind:?}"
            );
            assert_eq!(
                decide(
                    TurnOutcome::Failed(&error),
                    &progress(2, 1),
                    &policy(),
                    None
                ),
                TurnDecision::Finish { success: false },
                "{kind:?}"
            );
        }
    }

    #[test]
    fn typed_failover_cannot_override_local_or_provider_refusals() {
        for error in [
            crate::error::Error::Io(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "wire",
            ))),
            crate::error::Error::session("503 service unavailable"),
            crate::error::Error::Aborted,
        ] {
            assert_eq!(classify_call_failover(&error), None, "{error}");
        }
        for text in [
            "401 unauthorized; peer disconnected",
            "400 bad request; overloaded",
            "SESSION_PERSISTENCE_FAILED: connection reset",
            "503 service unavailable: context_length_exceeded",
        ] {
            let error = crate::error::Error::Io(Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                text,
            )));
            assert_eq!(classify_call_failover(&error), None, "{text}");
        }
    }

    #[test]
    fn a_silent_context_overflow_stops_all_reentry_once_the_window_is_known() {
        // A SILENT overflow: the provider's prose reads transient, and only
        // input tokens > context window reveals that the request can never fit.
        // Once known, the overflow must block both retries and chain swaps;
        // prose-only failover classification cannot recover that evidence.
        let silent = errored_message(Some("500 internal server error"), 250_000);
        let p = policy();
        assert_eq!(
            decide(
                TurnOutcome::Completed(&silent),
                &progress(0, 0),
                &p,
                Some(200_000)
            ),
            TurnDecision::Finish { success: false },
            "a silent overflow must not burn retry or failover budgets"
        );
        assert!(
            matches!(
                decide(TurnOutcome::Completed(&silent), &progress(0, 0), &p, None),
                TurnDecision::Retry { .. }
            ),
            "without the window the same message is indistinguishable from a 500"
        );
    }

    #[test]
    fn a_self_describing_overflow_needs_no_window() {
        // Text the provider spells out is caught either way, which is why the
        // print/RPC divergence went unnoticed: the common overflow says so.
        let spelled_out =
            errored_message(Some("prompt is too long: 250000 tokens > 200000"), 250_000);
        let p = policy();
        for window in [None, Some(200_000)] {
            assert_eq!(
                decide(
                    TurnOutcome::Completed(&spelled_out),
                    &progress(0, 0),
                    &p,
                    window
                ),
                TurnDecision::Finish { success: false },
                "window={window:?}"
            );
        }
    }

    #[test]
    fn context_compaction_requires_provider_overflow_and_preserves_terminal_refusals() {
        use crate::error::Error;

        let overflow = Error::api("context_length_exceeded: prompt is too long");
        assert!(needs_context_compaction(
            TurnOutcome::Failed(&overflow),
            None
        ));
        for error in [
            Error::session("context_length_exceeded"),
            Error::Auth("context_length_exceeded".to_string()),
            Error::api("HTTP 401 unauthorized: context_length_exceeded"),
            Error::api("HTTP 413: context_length_exceeded"),
            Error::api(Error::session_persistence("context_length_exceeded").to_string()),
        ] {
            assert!(
                !needs_context_compaction(TurnOutcome::Failed(&error), Some(8_192)),
                "{error}",
            );
        }
        let silent = errored_message(Some("500 internal server error"), 8_193);
        assert!(needs_context_compaction(
            TurnOutcome::Completed(&silent),
            Some(8_192),
        ));
        assert!(!needs_context_compaction(
            TurnOutcome::Completed(&silent),
            None
        ));
        let payload = errored_message(Some("HTTP 413: payload rejected"), 8_193);
        assert!(needs_context_compaction(
            TurnOutcome::Completed(&payload),
            Some(8_192),
        ));
    }

    #[test]
    fn call_errors_classify_from_the_typed_error_before_its_prose() {
        let persistence = crate::error::Error::session_persistence("write failed");
        assert!(!call_error_is_retryable(&persistence));

        let transient = crate::error::Error::Api("503 service unavailable".to_string());
        assert!(call_error_is_retryable(&transient));

        let loud = crate::error::Error::Api("401 unauthorized: invalid api key".to_string());
        assert!(!call_error_is_retryable(&loud));
    }

    #[test]
    fn restored_cooldown_preserves_exact_deadlines_without_clamping() {
        let wall = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let anchor = Instant::now();
        for configured_secs in [0, 60, u64::MAX] {
            for remaining in [
                Duration::from_nanos(1),
                Duration::from_micros(500),
                Duration::from_secs(40),
                Duration::from_secs(120),
            ] {
                let deadline = wall + chrono::Duration::from_std(remaining).unwrap();
                let tracker =
                    CooldownTracker::from_deadline_at(configured_secs, deadline, wall, anchor);
                assert!(!tracker.should_use_primary(anchor));
                let just_before = (anchor + remaining)
                    .checked_sub(Duration::from_nanos(1))
                    .expect("deadline is after the anchor");
                assert!(!tracker.should_use_primary(just_before));
                assert!(tracker.should_use_primary(anchor + remaining));
            }
        }
    }

    #[test]
    fn elapsed_restored_deadlines_do_not_depend_on_instant_subtraction() {
        let wall = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let anchor = Instant::now();
        for configured_secs in [0, 60, u64::MAX] {
            for deadline in [wall, wall - chrono::Duration::nanoseconds(1)] {
                let tracker =
                    CooldownTracker::from_deadline_at(configured_secs, deadline, wall, anchor);
                assert!(tracker.should_use_primary(anchor));
            }
        }
    }

    #[test]
    fn a_new_failure_uses_the_configured_not_the_restored_interval() {
        let wall = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let anchor = Instant::now();
        for reset_first in [false, true] {
            let mut tracker = CooldownTracker::from_deadline_at(
                60,
                wall + chrono::Duration::seconds(120),
                wall,
                anchor,
            );
            if reset_first {
                tracker.reset();
                assert!(tracker.should_use_primary(anchor));
            }
            tracker.record_primary_failure(anchor);
            assert!(!tracker.should_use_primary(anchor + Duration::from_secs(59)));
            assert!(tracker.should_use_primary(anchor + Duration::from_secs(60)));
        }
    }

    #[test]
    fn a_clock_sample_before_the_failure_cannot_expire_a_zero_cooldown() {
        let anchor = Instant::now();
        let mut tracker = CooldownTracker::new(0);
        tracker.record_primary_failure(anchor + Duration::from_secs(1));
        assert!(!tracker.should_use_primary(anchor));
        assert!(tracker.should_use_primary(anchor + Duration::from_secs(1)));
    }

    #[test]
    fn missing_or_invalid_persisted_deadlines_restart_the_effective_cooldown() {
        use crate::session::{ModelChangeFailover, Session};

        let wall = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        for deadline in [None, Some(""), Some("not-a-timestamp")] {
            for persisted_secs in [None, Some(45), Some(0)] {
                let mut session = Session::in_memory();
                session.append_model_change_with_role_and_failover(
                    "openai".to_string(),
                    "gpt-y".to_string(),
                    Some("failover".to_string()),
                    Some(ModelChangeFailover {
                        primary_provider: "anthropic".to_string(),
                        primary_model_id: "claude-x".to_string(),
                        primary_thinking_level: Some("high".to_string()),
                        fallback_provider: "openai".to_string(),
                        fallback_model_id: "gpt-y".to_string(),
                        chain_position: Some(2),
                        cooldown_deadline: deadline.map(str::to_string),
                        cooldown_secs: persisted_secs,
                        lifecycle_id: Some("restart-lifecycle".to_string()),
                    }),
                );
                let state = FailoverState::reconstruct_from_session(&session, 75, wall);
                let anchor = state.cooldown().unwrap().failed_at().unwrap();
                let interval = Duration::from_secs(persisted_secs.unwrap_or(75));
                assert_eq!(state.primary(), Some(&primary("anthropic", "claude-x")));
                assert_eq!(state.chain_position(), 2);
                assert_eq!(state.lifecycle_id(), Some("restart-lifecycle"));
                if !interval.is_zero() {
                    assert!(!state.should_restore_primary(anchor));
                    let just_before = (anchor + interval)
                        .checked_sub(Duration::from_nanos(1))
                        .expect("interval is non-zero");
                    assert!(!state.should_restore_primary(just_before));
                }
                assert!(state.should_restore_primary(anchor + interval));
            }
        }
    }

    #[test]
    fn permanent_client_responses_block_both_recovery_paths() {
        for status in [400, 404, 405, 410, 413, 415, 422] {
            for prefix in [
                format!("HTTP {status}"),
                format!("status code = {status}"),
                format!("{status}"),
                format!("{{\"status\":{status}}}"),
            ] {
                let text = format!("{prefix}: invalid request; retry delay; request=req503429abc");
                let message = errored_message(Some(&text), 0);
                let error = crate::error::Error::api(text.clone());
                assert_eq!(classify_failover(&text), None, "{text}");
                assert!(!error_result_is_retryable(&message, None), "{text}");
                assert!(!call_error_is_retryable(&error), "{text}");
                for state in [progress(0, 0), progress(2, 0), progress(2, 1)] {
                    for outcome in [
                        TurnOutcome::Completed(&message),
                        TurnOutcome::Failed(&error),
                    ] {
                        assert_eq!(
                            decide(outcome, &state, &policy(), None),
                            TurnDecision::Finish { success: false },
                            "{text}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn diagnostic_numbers_do_not_invent_retry_or_failover_evidence() {
        for text in [
            "invalid schema: request=req429abcdef",
            "invalid response: request_id=503",
            "bad payload: elapsed=5000ms; tokens=1504",
            "unexpected reply: trace=req_529_z",
            "5000 bytes in an invalid response",
            "503abc is an unknown model",
        ] {
            let message = errored_message(Some(text), 0);
            let error = crate::error::Error::api(text);
            assert_eq!(classify_failover(text), None, "{text}");
            assert!(!error_result_is_retryable(&message, None), "{text}");
            assert!(!call_error_is_retryable(&error), "{text}");
            for outcome in [
                TurnOutcome::Completed(&message),
                TurnOutcome::Failed(&error),
            ] {
                assert_eq!(
                    decide(outcome, &progress(0, 0), &policy(), None),
                    TurnDecision::Finish { success: false },
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn response_status_not_body_numbers_selects_the_capacity_class() {
        for (text, expected) in [
            ("HTTP 503: request_id=429", FailoverClass::Overload),
            ("HTTP 500: attempt=429", FailoverClass::Overload),
            ("HTTP 504: quota_counter=429", FailoverClass::Transient),
            ("HTTP 429: request_id=503", FailoverClass::Quota),
        ] {
            assert_eq!(classify_failover(text), Some(expected), "{text}");
            let message = errored_message(Some(text), 0);
            let error = crate::error::Error::api(text);
            assert!(error_result_is_retryable(&message, None), "{text}");
            assert!(call_error_is_retryable(&error), "{text}");
        }
    }

    #[test]
    fn terse_transient_statuses_retry_then_fail_over_within_budgets() {
        for status in [408, 429, 500, 502, 503, 504, 507, 529, 599] {
            for text in [
                format!("HTTP {status}"),
                format!("status code: {status}"),
                format!("{status}"),
                format!("Vendor API error ({status}): opaque"),
                format!("{{\"status\":{status}}}"),
                format!("{{\"statusCode\":\"{status}\"}}"),
            ] {
                let message = errored_message(Some(&text), 0);
                let error = crate::error::Error::provider("test", text.clone());
                assert!(classify_failover(&text).is_some(), "{text}");
                assert!(error_result_is_retryable(&message, None), "{text}");
                assert!(call_error_is_retryable(&error), "{text}");
                for outcome in [
                    TurnOutcome::Completed(&message),
                    TurnOutcome::Failed(&error),
                ] {
                    assert_eq!(
                        decide(outcome, &progress(0, 0), &policy(), None),
                        TurnDecision::Retry {
                            attempt: 1,
                            delay_ms: 500,
                        },
                        "{text}"
                    );
                    assert_eq!(
                        decide(outcome, &progress(2, 0), &policy(), None),
                        TurnDecision::FailOver,
                        "{text}"
                    );
                    assert_eq!(
                        decide(outcome, &progress(2, 1), &policy(), None),
                        TurnDecision::Finish { success: false },
                        "{text}"
                    );
                }
            }
        }
    }

    #[test]
    fn exhausted_credits_can_switch_providers_without_retrying_the_same_key() {
        for text in [
            "HTTP 400: credit balance is too low",
            "HTTP 402: not enough credits",
            "HTTP 400: insufficient_quota",
            "HTTP 400: usage_limit_reached",
            "HTTP 400: quota exhausted",
            "HTTP 400: quota_exhausted",
            "HTTP 400: quota will reset tomorrow",
            "HTTP 400: exhausted your capacity",
            "HTTP 402: billing_not_active",
            "HTTP 402",
        ] {
            assert_eq!(classify_failover(text), Some(FailoverClass::Quota));
            let message = errored_message(Some(text), 0);
            let error = crate::error::Error::api(text);
            assert!(!error_result_is_retryable(&message, None), "{text}");
            assert!(!call_error_is_retryable(&error), "{text}");
            for outcome in [
                TurnOutcome::Completed(&message),
                TurnOutcome::Failed(&error),
            ] {
                assert_eq!(
                    decide(outcome, &progress(0, 0), &policy(), None),
                    TurnDecision::FailOver,
                    "{text}"
                );
            }
        }
        assert_eq!(classify_failover("HTTP 401: insufficient_quota"), None);
        assert_eq!(classify_failover("HTTP 400: invalid billing field"), None);
    }

    #[test]
    fn exhausted_credential_pools_skip_retries_and_obey_fallback_filters_and_budgets() {
        let error = crate::auth::CredentialResolution::Exhausted {
            retry_after: Duration::from_secs(15),
        }
        .into_result("openai")
        .expect_err("configured pool is cooling");
        let text = error.to_string();
        let message = errored_message(Some(&text), 0);
        assert!(!call_error_is_retryable(&error));
        assert!(!error_result_is_retryable(&message, None));
        assert_eq!(classify_failover(&text), Some(FailoverClass::Quota));

        for outcome in [
            TurnOutcome::Completed(&message),
            TurnOutcome::Failed(&error),
        ] {
            assert!(
                !is_credential_rate_limit(outcome),
                "local exhaustion is not another provider failure"
            );
            for filter in [
                FallbackOn::Any,
                FallbackOn::UsageLimit,
                FallbackOn::ExceptUsageLimit,
            ] {
                let allowed = !matches!(filter, FallbackOn::UsageLimit);
                let policy = RetryPolicy {
                    fallback_on: filter,
                    ..policy()
                };
                for retries in [0, policy.max_retries] {
                    // A temporarily cooling pool is a throttle, not account
                    // exhaustion. No spare same-provider retry can bypass it.
                    assert_eq!(
                        decide(outcome, &progress(retries, 0), &policy, None),
                        if allowed {
                            TurnDecision::FailOver
                        } else {
                            TurnDecision::Finish { success: false }
                        },
                        "{filter:?}, retries={retries}",
                    );
                    assert_eq!(
                        decide(
                            outcome,
                            &progress(retries, policy.max_failovers_per_turn),
                            &policy,
                            None
                        ),
                        TurnDecision::Finish { success: false },
                    );
                    assert_eq!(
                        decide(
                            outcome,
                            &progress(retries, 0),
                            &RetryPolicy {
                                model_fallback: false,
                                ..policy
                            },
                            None
                        ),
                        TurnDecision::Finish { success: false },
                    );
                    assert_eq!(
                        decide(
                            outcome,
                            &TurnProgress {
                                stream_can_retry: false,
                                ..progress(retries, 0)
                            },
                            &policy,
                            None
                        ),
                        TurnDecision::Finish { success: false },
                    );
                }
            }
        }
    }

    #[test]
    fn local_admission_persistence_and_abort_outrank_credential_pool_exhaustion() {
        let exhausted = crate::auth::CredentialResolution::Exhausted {
            retry_after: Duration::from_secs(15),
        }
        .into_result("openai")
        .expect_err("configured pool is cooling")
        .to_string();
        let admission =
            crate::error::Error::validation(format!("Provider admission unavailable: {exhausted}"));
        assert_eq!(
            decide(
                TurnOutcome::Failed(&admission),
                &progress(0, 0),
                &policy(),
                None
            ),
            TurnDecision::Finish { success: false },
            "refusal before accepting a prompt cannot become an automatic continuation",
        );
        assert!(!is_credential_rate_limit(TurnOutcome::Failed(&admission)));

        let persistence_text = format!(
            "{} {exhausted}",
            crate::error::Error::SESSION_PERSISTENCE_PREFIX
        );
        let persistence_error = crate::error::Error::api(&persistence_text);
        let persistence_message = errored_message(Some(&persistence_text), 0);
        let abort_error = crate::error::Error::Aborted;
        let mut abort_message = errored_message(Some(&exhausted), 0);
        abort_message.stop_reason = crate::model::StopReason::Aborted;
        for (outcome, expected) in [
            (
                TurnOutcome::Failed(&persistence_error),
                TerminalReason::SessionPersistence,
            ),
            (
                TurnOutcome::Completed(&persistence_message),
                TerminalReason::SessionPersistence,
            ),
            (TurnOutcome::Failed(&abort_error), TerminalReason::Aborted),
            (
                TurnOutcome::Completed(&abort_message),
                TerminalReason::Aborted,
            ),
        ] {
            assert_eq!(
                decide(outcome, &progress(0, 0), &policy(), None),
                TurnDecision::Terminal(expected)
            );
            assert!(!is_credential_rate_limit(outcome));
        }

        let real_quota = crate::error::Error::provider("openai", "HTTP 429: rate limit exceeded");
        let real_message = errored_message(Some("HTTP 429: rate limit exceeded"), 0);
        assert!(is_credential_rate_limit(TurnOutcome::Failed(&real_quota)));
        assert!(is_credential_rate_limit(TurnOutcome::Completed(
            &real_message
        )));
    }

    #[test]
    fn a_leading_permanent_status_cannot_be_overridden_by_a_quoted_status() {
        for text in [
            "400 invalid request; body mentions HTTP 503",
            "401 rejected; body mentions HTTP 503",
            "403 rejected; body mentions HTTP 429",
        ] {
            let message = errored_message(Some(text), 0);
            let error = crate::error::Error::provider("test", text);
            assert_eq!(classify_failover(text), None, "{text}");
            assert!(!error_result_is_retryable(&message, None), "{text}");
            assert!(!call_error_is_retryable(&error), "{text}");
            assert_eq!(
                decide(
                    TurnOutcome::Failed(&error),
                    &progress(0, 0),
                    &policy(),
                    None
                ),
                TurnDecision::Finish { success: false },
                "{text}"
            );
        }
    }

    #[test]
    fn unknown_provider_errors_do_not_open_a_failover_lifecycle() {
        for text in ["invalid schema", "unrecognized response", ""] {
            let message = errored_message(Some(text), 0);
            let error = crate::error::Error::api(text);
            for outcome in [
                TurnOutcome::Completed(&message),
                TurnOutcome::Failed(&error),
            ] {
                for state in [progress(0, 0), progress(2, 0)] {
                    assert_eq!(
                        decide(outcome, &state, &policy(), None),
                        TurnDecision::Finish { success: false },
                        "{text}"
                    );
                }
            }
        }
    }

    #[test]
    fn typed_transport_causes_do_not_override_explicit_recovery_refusals() {
        for text in [
            "HTTP 400: invalid request; request_id=503",
            "HTTP 403: retry delay",
            "HTTP 503: prompt is too long",
        ] {
            let error = crate::error::Error::Io(Box::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                text,
            )));
            assert!(error.is_transient());
            assert!(!call_error_is_retryable(&error), "{text}");
            assert_eq!(
                decide(
                    TurnOutcome::Failed(&error),
                    &progress(0, 0),
                    &policy(),
                    None
                ),
                TurnDecision::Finish { success: false },
                "{text}"
            );
        }
    }

    #[test]
    fn prose_timeouts_are_recoverable_without_an_http_status() {
        for text in ["request timed out", "upstream timeout"] {
            let message = errored_message(Some(text), 0);
            let error = crate::error::Error::api(text);
            assert_eq!(classify_failover(text), Some(FailoverClass::Transient));
            assert!(error_result_is_retryable(&message, None));
            assert!(call_error_is_retryable(&error));
            assert!(matches!(
                decide(
                    TurnOutcome::Failed(&error),
                    &progress(0, 0),
                    &policy(),
                    None
                ),
                TurnDecision::Retry { .. }
            ));
        }
    }
}
