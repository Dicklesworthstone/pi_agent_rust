//! Provider implementations.
//!
//! This module contains concrete implementations of the Provider trait
//! for various LLM APIs.

use crate::error::{Error, Result};
use crate::extensions::{ExtensionManager, ExtensionRuntimeHandle, JsExtensionRuntimeHandle};
use crate::http::client::{Client, HttpTransport, RequestBuilder, TransportResponse};
use crate::model::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, StopReason, TextContent, Usage,
};
use crate::models::{ModelEntry, extension_provider_bindings};
use crate::provider::{Context, Provider, StreamEvent, StreamOptions};
use crate::provider_metadata::{
    PROVIDER_METADATA, canonical_provider_id, provider_routing_defaults,
};
use crate::vcr::{VCR_ENV_MODE, VcrRecorder};
use async_trait::async_trait;
use base64::Engine as _;
use chrono::Utc;
use futures::StreamExt;
use futures::stream;
use futures::stream::Stream;
use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::pin::Pin;
use std::sync::Arc;
use url::Url;

pub mod anthropic;
pub mod azure;
pub mod bedrock;
pub mod cohere;
pub mod copilot;
pub mod cursor;
mod extension_stream;
pub mod gemini;
pub mod gitlab;
pub mod model_fetch;
pub mod openai;
pub mod openai_responses;
mod tool_schema;
pub use tool_schema::anthropic_tool_schema;
pub mod vertex;

pub use model_fetch::{
    DISABLE_CACHE_ENV, MODEL_CACHE_TTL, ModelCatalogSource, ProviderModelCatalog,
    ProviderModelCatalogFetchPlan, fetch_provider_model_catalog, fetch_provider_models,
    persist_provider_model_catalog, prepare_provider_model_catalog_fetch,
    refresh_provider_model_catalog, refresh_provider_models, static_registry_models,
};

/// Return the static [`crate::provider::ProviderCapabilities`] declared by a built-in
/// or preset provider ID without requiring live credentials or provider instantiation.
#[must_use]
pub fn provider_capabilities_for_id(provider_id: &str) -> crate::provider::ProviderCapabilities {
    let canonical = canonical_provider_id(provider_id).unwrap_or_else(|| provider_id.trim());
    if canonical.eq_ignore_ascii_case("gitlab") {
        crate::provider::ProviderCapabilities {
            multi_turn: true,
            tool_use: true,
            native_tool_wire: false,
            streaming: false,
            vision: false,
            authoritative_usage: false,
        }
    } else if canonical.eq_ignore_ascii_case("cursor") {
        crate::provider::ProviderCapabilities {
            multi_turn: true,
            tool_use: true,
            native_tool_wire: false,
            streaming: true,
            vision: false,
            authoritative_usage: true,
        }
    } else {
        crate::provider::ProviderCapabilities::default()
    }
}

/// Offer a fully built request body to the `before_provider_request`
/// extension hook (gh #167 / bd-1q31s core, bd-dzddo breadth).
///
/// Returns a validated rewritten body to send verbatim, or `None` to keep the
/// original. Every failure path — serialization, hook error, rejected rewrite —
/// fails open to the original request. Auth material is never part of the
/// exchange: the event carries only the JSON body plus routing metadata.
pub(super) async fn offer_before_provider_request<B, V>(
    options: &StreamOptions,
    provider: &str,
    api: &str,
    model: &str,
    base_url: &str,
    body: &B,
    validate: V,
) -> Option<serde_json::Value>
where
    B: serde::Serialize + Sync,
    V: FnOnce(serde_json::Value) -> std::result::Result<serde_json::Value, String> + Send,
{
    let hook = options.before_provider_request.as_ref()?;
    let original = match serde_json::to_value(body) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(
                "failed to serialize request body for before_provider_request (fail-open): {err}"
            );
            return None;
        }
    };
    let event = crate::provider::BeforeProviderRequestEvent {
        provider: provider.to_string(),
        api: api.to_string(),
        model: model.to_string(),
        base_url: base_url.to_string(),
        payload: original,
    };
    let mutated = hook.rewrite(event).await?;
    match validate(mutated) {
        Ok(validated) => Some(validated),
        Err(reason) => {
            tracing::warn!(
                "before_provider_request rewrite rejected (fail-open, original request kept): {reason}"
            );
            None
        }
    }
}

/// Structural validation shared by the JSON-body provider routes.
///
/// A rewrite must remain a JSON object, keep each required key as a non-empty
/// string / an array respectively, and has stream-critical key/values
/// re-imposed (e.g. `stream: true` where the SSE reader depends on it).
pub(super) fn validate_streamed_json_rewrite(
    mut value: serde_json::Value,
    required_string_keys: &[&str],
    required_array_keys: &[&str],
    forced: &[(&str, serde_json::Value)],
) -> std::result::Result<serde_json::Value, String> {
    let Some(object) = value.as_object_mut() else {
        return Err("rewrite is not a JSON object".to_string());
    };
    for key in required_string_keys {
        match object.get(*key) {
            Some(serde_json::Value::String(s)) if !s.is_empty() => {}
            _ => return Err(format!("rewrite is missing a non-empty string `{key}`")),
        }
    }
    for key in required_array_keys {
        if !object.get(*key).is_some_and(serde_json::Value::is_array) {
            return Err(format!("rewrite is missing a `{key}` array"));
        }
    }
    for (key, forced_value) in forced {
        object.insert((*key).to_string(), forced_value.clone());
    }
    Ok(value)
}

pub(super) fn first_non_empty_header_value_case_insensitive(
    headers: &HashMap<String, String>,
    names: &[&str],
) -> Option<String> {
    headers.iter().find_map(|(key, value)| {
        names
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
            .then_some(value.trim())
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    })
}

pub(super) fn apply_headers_ignoring_blank_auth_overrides<'a>(
    mut request: RequestBuilder<'a>,
    headers: &HashMap<String, String>,
    auth_names: &[&str],
) -> RequestBuilder<'a> {
    for (key, value) in headers {
        let is_blank_auth_override =
            auth_names.iter().any(|name| key.eq_ignore_ascii_case(name)) && value.trim().is_empty();
        if is_blank_auth_override {
            continue;
        }
        request = request.header(key, value);
    }
    request
}

/// Capture one case-insensitive header snapshot for a multi-request provider
/// operation. The request layer overrides compatibility headers; blank auth
/// overrides retain the lower layer. Conflicting aliases within one layer
/// have no declared precedence and must not choose credentials by map order.
pub(super) fn resolve_request_headers(
    compatibility: Option<&HashMap<String, String>>,
    request: &HashMap<String, String>,
    auth_names: &[&str],
) -> Result<HashMap<String, String>> {
    let mut resolved = HashMap::new();
    for headers in compatibility.into_iter().chain(std::iter::once(request)) {
        let mut layer = HashMap::new();
        for (name, value) in headers {
            if auth_names
                .iter()
                .any(|auth| name.eq_ignore_ascii_case(auth))
                && value.trim().is_empty()
            {
                continue;
            }
            let name = name.to_ascii_lowercase();
            if layer.get(&name).is_some_and(|previous| previous != value) {
                // Values may contain credentials; even this admission error
                // must identify only the conflicting header name.
                return Err(Error::config(format!(
                    "Conflicting values for case-insensitive request header {name:?}"
                )));
            }
            layer.insert(name, value.clone());
        }
        resolved.extend(layer);
    }
    Ok(resolved)
}

fn base_url_targets_loopback(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url) else {
        return false;
    };
    match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(addr)) => addr.is_loopback(),
        Some(url::Host::Ipv6(addr)) => addr.is_loopback(),
        _ => false,
    }
}

fn vcr_client_if_enabled(base_url: &str) -> Result<Option<Client>> {
    if env::var(VCR_ENV_MODE).is_err() {
        return Ok(None);
    }

    if base_url_targets_loopback(base_url) && env::var("PI_VCR_ALLOW_LOOPBACK").is_err() {
        return Ok(None);
    }

    let test_name = env::var("PI_VCR_TEST_NAME").unwrap_or_else(|_| "pi_runtime".to_string());
    let recorder = VcrRecorder::new(&test_name)?;
    Ok(Some(Client::new().with_vcr(recorder)))
}

/// Canonical origin accepted by the extension-owned in-memory HTTP bridge.
/// It cannot be used for arbitrary URLs, real loopback listeners, or TLS.
fn extension_http_origin(value: &str) -> Result<String> {
    let url = Url::parse(value)
        .map_err(|error| Error::config(format!("Invalid virtual HTTP provider URL: {error}")))?;
    let loopback = matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
    );
    if url.scheme() != "http"
        || !loopback
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() == Some(0)
    {
        return Err(Error::config(
            "Virtual HTTP providers require a loopback HTTP origin without URL credentials",
        ));
    }
    Ok(url.origin().ascii_serialization())
}

fn extension_http_provider_binding(
    manager: &ExtensionManager,
    entry: &ModelEntry,
) -> Result<Option<(String, String)>> {
    let specs = manager.extension_providers();
    extension_provider_bindings(&specs)?;
    let requested = extension_provider_key(&entry.model.provider);
    let Some(spec) = specs.iter().find(|spec| {
        spec.get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| extension_provider_key(id) == requested)
    }) else {
        return Ok(None);
    };
    if spec
        .get("virtualHttpServer")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Ok(None);
    }
    // The manager stamps this owner from the actual JS runtime snapshot.
    // The runtime will independently verify the provider's live server binding
    // when each request starts; this marker alone never grants dispatch rights.
    if spec
        .get("extension_id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(Error::config("Virtual HTTP provider has no runtime owner"));
    }
    let base_url = spec
        .get("baseUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::config("Virtual HTTP provider has no registered base URL"))?;
    let origin = extension_http_origin(base_url)?;
    if extension_http_origin(&entry.model.base_url)? != origin {
        return Err(Error::config(
            "Model URL does not match its extension-owned virtual HTTP provider origin",
        ));
    }
    let provider_id = spec
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::config("Virtual HTTP provider has no registered identity"))?;
    Ok(Some((provider_id.trim().to_string(), origin)))
}

struct ExtensionHttpTransport {
    runtime: JsExtensionRuntimeHandle,
    provider_id: String,
    origin: String,
}

impl std::fmt::Debug for ExtensionHttpTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtensionHttpTransport")
            .field("provider_id", &self.provider_id)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

struct ExtensionHttpStream {
    runtime: JsExtensionRuntimeHandle,
    stream_id: Option<String>,
}

impl Drop for ExtensionHttpStream {
    fn drop(&mut self) {
        if let Some(stream_id) = self.stream_id.take() {
            self.runtime
                .provider_stream_simple_cancel_best_effort(stream_id);
        }
    }
}

impl ExtensionHttpStream {
    const COMMAND_TIMEOUT_MS: u64 = 600_000;

    async fn next_frame(&mut self) -> Result<Option<Value>> {
        loop {
            let Some(stream_id) = self.stream_id.clone() else {
                return Ok(None);
            };
            let frame = self
                .runtime
                .provider_stream_simple_next(stream_id, Self::COMMAND_TIMEOUT_MS)
                .await?;
            let Some(frame) = frame else {
                self.stream_id = None;
                return Ok(None);
            };
            if frame.get("pending").and_then(Value::as_bool) == Some(true) {
                // Polling leaves the JS actor free to process upstream HTTP,
                // timers, and cancellation while a local handler awaits data.
                let now = asupersync::Cx::current()
                    .and_then(|cx| cx.timer_driver())
                    .map_or_else(asupersync::time::wall_now, |timer| timer.now());
                asupersync::time::sleep(now, std::time::Duration::from_millis(5)).await;
                continue;
            }
            return Ok(Some(frame));
        }
    }
}

#[async_trait]
impl HttpTransport for ExtensionHttpTransport {
    #[allow(clippy::too_many_lines)]
    async fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<TransportResponse> {
        if extension_http_origin(url)? != self.origin {
            return Err(Error::api(
                "Virtual HTTP provider request escaped its registered origin",
            ));
        }
        if body.len() > 10 * 1024 * 1024 {
            return Err(Error::api("Virtual HTTP request exceeds 10 MiB"));
        }
        let header_map: serde_json::Map<String, Value> = headers
            .iter()
            .map(|(name, value)| (name.clone(), Value::String(value.clone())))
            .collect();
        let request = serde_json::json!({
            "url": url,
            "method": method,
            "headers": header_map,
            "body_bytes": base64::engine::general_purpose::STANDARD.encode(body),
        });
        let stream_id = self
            .runtime
            .provider_http_stream_start(
                &self.provider_id,
                request,
                ExtensionHttpStream::COMMAND_TIMEOUT_MS,
            )
            .await?;
        // The guard covers errors and cancellation before headers as well as
        // an abandoned response body. No fallback to a real socket is allowed.
        let mut state = ExtensionHttpStream {
            runtime: self.runtime.clone(),
            stream_id: Some(stream_id),
        };
        let head = state
            .next_frame()
            .await?
            .ok_or_else(|| Error::api("Virtual HTTP response ended before headers"))?;
        let status = head
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|status| u16::try_from(status).ok())
            .filter(|status| (100..=599).contains(status))
            .ok_or_else(|| Error::api("Invalid virtual HTTP response status"))?;
        let response_header_map = head
            .get("headers")
            .and_then(Value::as_object)
            .ok_or_else(|| Error::api("Invalid virtual HTTP response headers"))?;
        if response_header_map.len() > 100 {
            return Err(Error::api("Virtual HTTP response exceeds 100 headers"));
        }
        let response_headers = response_header_map
            .iter()
            .map(|(name, value)| {
                value
                    .as_str()
                    .map(|value| (name.clone(), value.to_string()))
                    .ok_or_else(|| Error::api("Invalid virtual HTTP response header value"))
            })
            .collect::<Result<Vec<_>>>()?;
        if response_headers
            .iter()
            .map(|(name, value)| name.len().saturating_add(value.len()))
            .sum::<usize>()
            > 64 * 1024
        {
            return Err(Error::api("Virtual HTTP response headers exceed 64 KiB"));
        }
        let stream = stream::try_unfold(state, |mut state| async move {
            loop {
                let Some(frame) = state.next_frame().await.map_err(std::io::Error::other)? else {
                    return Ok(None);
                };
                let encoded = frame
                    .get("body_bytes")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "Invalid virtual HTTP body frame",
                        )
                    })?;
                if encoded.len() > (1024_usize * 1024).div_ceil(3) * 4 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Virtual HTTP body frame exceeds 1 MiB",
                    ));
                }
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                if bytes.len() > 1024 * 1024 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Virtual HTTP body frame exceeds 1 MiB",
                    ));
                }
                if !bytes.is_empty() {
                    return Ok(Some((bytes, state)));
                }
            }
        })
        .boxed();
        Ok((status, response_headers, stream))
    }
}

struct ExtensionStreamSimpleProvider {
    model: crate::provider::Model,
    runtime: ExtensionRuntimeHandle,
}

struct ExtensionStreamSimpleState {
    runtime: ExtensionRuntimeHandle,
    stream_id: Option<String>,
    decoder: extension_stream::Decoder,
    /// Buffered events to drain before polling the next extension chunk.
    pending_events: std::collections::VecDeque<StreamEvent>,
}

impl Drop for ExtensionStreamSimpleState {
    fn drop(&mut self) {
        if let Some(stream_id) = self.stream_id.take() {
            self.runtime
                .provider_stream_simple_cancel_best_effort(stream_id);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderRouteKind {
    NativeAnthropic,
    NativeOpenAICompletions,
    NativeOpenAIResponses,
    NativeOpenAICodexResponses,
    NativeCohere,
    NativeCursor,
    NativeGoogle,
    NativeGoogleGeminiCli,
    NativeGoogleVertex,
    NativeBedrock,
    NativeAzure,
    NativeCopilot,
    NativeGitlab,
    ApiAnthropicMessages,
    ApiOpenAICompletions,
    ApiOpenAIResponses,
    ApiOpenAICodexResponses,
    ApiCohereChat,
    ApiGoogleGenerativeAi,
    ApiGoogleGeminiCli,
}

impl ProviderRouteKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::NativeAnthropic => "native:anthropic",
            Self::NativeOpenAICompletions => "native:openai-completions",
            Self::NativeOpenAIResponses => "native:openai-responses",
            Self::NativeOpenAICodexResponses => "native:openai-codex-responses",
            Self::NativeCohere => "native:cohere",
            Self::NativeCursor => "native:cursor",
            Self::NativeGoogle => "native:google",
            Self::NativeGoogleGeminiCli => "native:google-gemini-cli",
            Self::NativeGoogleVertex => "native:google-vertex",
            Self::NativeBedrock => "native:amazon-bedrock",
            Self::NativeAzure => "native:azure-openai",
            Self::NativeCopilot => "native:github-copilot",
            Self::NativeGitlab => "native:gitlab",
            Self::ApiAnthropicMessages => "api:anthropic-messages",
            Self::ApiOpenAICompletions => "api:openai-completions",
            Self::ApiOpenAIResponses => "api:openai-responses",
            Self::ApiOpenAICodexResponses => "api:openai-codex-responses",
            Self::ApiCohereChat => "api:cohere-chat",
            Self::ApiGoogleGenerativeAi => "api:google-generative-ai",
            Self::ApiGoogleGeminiCli => "api:google-gemini-cli",
        }
    }
}

fn extension_provider_key(provider: &str) -> String {
    provider.trim().to_ascii_lowercase()
}

fn extension_stream_simple_provider_id(
    manager: &ExtensionManager,
    requested_provider: &str,
) -> Result<Option<String>> {
    let requested_key = extension_provider_key(requested_provider);
    if requested_key.is_empty() {
        return Ok(None);
    }

    let provider_specs = manager.extension_providers();
    extension_provider_bindings(&provider_specs)?;
    let mut candidates = provider_specs
        .into_iter()
        .filter_map(|provider| {
            let provider_id = provider.get("id")?.as_str()?.trim();
            if extension_provider_key(provider_id) != requested_key {
                return None;
            }
            let has_stream_simple = provider
                .get("hasStreamSimple")
                .and_then(Value::as_bool)
                .or_else(|| provider.get("streamSimple").and_then(Value::as_bool))
                .unwrap_or(false);
            Some((provider_id.to_string(), has_stream_simple))
        })
        .collect::<Vec<_>>();
    candidates.sort_unstable();

    let mut provider_ids = candidates
        .iter()
        .map(|(provider_id, _)| provider_id.clone())
        .collect::<Vec<_>>();
    provider_ids.dedup();

    match provider_ids.as_slice() {
        [] => Ok(None),
        [provider_id] => {
            if candidates
                .iter()
                .any(|(_, has_stream_simple)| *has_stream_simple)
            {
                Ok(Some(provider_id.clone()))
            } else {
                Ok(None)
            }
        }
        _ => Err(Error::config(format!(
            "extension providers {provider_ids:?} resolve to the same normalized extension provider identity {requested_key:?}"
        ))),
    }
}

fn resolve_provider_route(entry: &ModelEntry) -> Result<(ProviderRouteKind, String, String)> {
    let canonical_provider =
        canonical_provider_id(&entry.model.provider).unwrap_or(entry.model.provider.as_str());
    let schema_api = provider_routing_defaults(&entry.model.provider).map(|defaults| defaults.api);
    let effective_api = if entry.model.api.is_empty() {
        schema_api.unwrap_or_default().to_string()
    } else {
        entry.model.api.clone()
    };

    let route = match canonical_provider {
        "anthropic" => ProviderRouteKind::NativeAnthropic,
        "openai" => {
            if effective_api == "openai-completions" {
                ProviderRouteKind::NativeOpenAICompletions
            } else {
                ProviderRouteKind::NativeOpenAIResponses
            }
        }
        "openai-codex" => ProviderRouteKind::NativeOpenAICodexResponses,
        "cohere" => ProviderRouteKind::NativeCohere,
        "cursor" => ProviderRouteKind::NativeCursor,
        "google" => ProviderRouteKind::NativeGoogle,
        "google-gemini-cli" | "google-antigravity" => ProviderRouteKind::NativeGoogleGeminiCli,
        "google-vertex" | "vertexai" => ProviderRouteKind::NativeGoogleVertex,
        "amazon-bedrock" | "bedrock" => ProviderRouteKind::NativeBedrock,
        "azure-openai" | "azure" | "azure-cognitive-services" | "azure-openai-responses" => {
            ProviderRouteKind::NativeAzure
        }
        "github-copilot" | "copilot" => ProviderRouteKind::NativeCopilot,
        "gitlab" | "gitlab-duo" => ProviderRouteKind::NativeGitlab,
        _ => match effective_api.as_str() {
            "anthropic-messages" => ProviderRouteKind::ApiAnthropicMessages,
            "openai-completions" => ProviderRouteKind::ApiOpenAICompletions,
            "openai-responses" => ProviderRouteKind::ApiOpenAIResponses,
            "openai-codex-responses" => ProviderRouteKind::ApiOpenAICodexResponses,
            "cohere-chat" => ProviderRouteKind::ApiCohereChat,
            "google-generative-ai" => ProviderRouteKind::ApiGoogleGenerativeAi,
            "google-gemini-cli" => ProviderRouteKind::ApiGoogleGeminiCli,
            "google-vertex" => ProviderRouteKind::NativeGoogleVertex,
            "bedrock-converse-stream" => ProviderRouteKind::NativeBedrock,
            "azure-openai-responses" => ProviderRouteKind::NativeAzure,
            _ => {
                let suggestions = suggest_similar_providers(&entry.model.provider);
                let msg = if suggestions.is_empty() {
                    format!("Provider not implemented (api: {effective_api})")
                } else {
                    format!(
                        "Provider not implemented (api: {effective_api}). Did you mean: {}?",
                        suggestions.join(", ")
                    )
                };
                return Err(Error::provider(&entry.model.provider, msg));
            }
        },
    };

    Ok((route, canonical_provider.to_string(), effective_api))
}

/// Levenshtein edit distance between two byte slices. Uses a single-row
/// buffer so memory is O(min(a,b)).
fn edit_distance(a: &[u8], b: &[u8]) -> usize {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let mut row: Vec<usize> = (0..=short.len()).collect();
    for (i, &lb) in long.iter().enumerate() {
        let mut prev = i;
        row[0] = i + 1;
        for (j, &sb) in short.iter().enumerate() {
            let cost = usize::from(lb != sb);
            let val = (row[j + 1] + 1).min(row[j] + 1).min(prev + cost);
            prev = row[j + 1];
            row[j + 1] = val;
        }
    }
    row[short.len()]
}

/// Maximum edit distance allowed for a fuzzy suggestion, scaled by the
/// length of the input so very short inputs don't produce false positives.
const fn max_edit_distance(input_len: usize) -> usize {
    match input_len {
        0..=2 => 0,
        3..=5 => 1,
        6..=9 => 2,
        _ => 3,
    }
}

/// Suggest provider names similar to `input` by checking prefix matching,
/// substring containment, and Levenshtein edit distance against all
/// canonical IDs and aliases.
fn suggest_similar_providers(input: &str) -> Vec<String> {
    let needle = input.to_lowercase();
    let needle_bytes = needle.as_bytes();
    let threshold = max_edit_distance(needle.len());
    let mut matches: Vec<(usize, String)> = Vec::new();

    for meta in PROVIDER_METADATA {
        let names: Vec<&str> = std::iter::once(meta.canonical_id)
            .chain(meta.aliases.iter().copied())
            .collect();
        let mut matched = false;
        for name in &names {
            let haystack = name.to_lowercase();
            // Tier 0: exact prefix match (highest quality)
            if haystack.starts_with(&needle) || needle.starts_with(&haystack) {
                matches.push((0, meta.canonical_id.to_string()));
                matched = true;
                break;
            }
            // Tier 1: substring containment
            if haystack.contains(&needle) || needle.contains(&haystack) {
                matches.push((1, meta.canonical_id.to_string()));
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        // Tier 2: edit distance (typo correction)
        if threshold > 0 {
            let mut best_dist = usize::MAX;
            for name in &names {
                let haystack = name.to_lowercase();
                let dist = edit_distance(needle_bytes, haystack.as_bytes());
                best_dist = best_dist.min(dist);
            }
            if best_dist <= threshold {
                // Encode distance in the sort key so closer matches rank higher
                matches.push((
                    2_usize.wrapping_add(best_dist),
                    meta.canonical_id.to_string(),
                ));
            }
        }
    }

    matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    matches.dedup_by(|a, b| a.1 == b.1);
    matches.truncate(3);
    matches.into_iter().map(|(_, name)| name).collect()
}

const AZURE_OPENAI_RESOURCE_ENV: &str = "AZURE_OPENAI_RESOURCE";
const AZURE_OPENAI_DEPLOYMENT_ENV: &str = "AZURE_OPENAI_DEPLOYMENT";
const AZURE_OPENAI_API_VERSION_ENV: &str = "AZURE_OPENAI_API_VERSION";

#[derive(Debug, Clone, PartialEq, Eq)]
struct AzureProviderRuntime {
    resource: String,
    deployment: String,
    api_version: String,
    endpoint_url: String,
}

fn trim_non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_azure_resource_from_host(host: &str) -> Option<String> {
    host.strip_suffix(".openai.azure.com")
        .or_else(|| host.strip_suffix(".cognitiveservices.azure.com"))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn parse_azure_base_url_details(
    base_url: &str,
) -> Result<(String, Option<String>, Option<String>)> {
    let url = Url::parse(base_url)
        .map_err(|err| Error::config(format!("Invalid Azure base_url '{base_url}': {err}")))?;
    let host = url.host_str().map(ToString::to_string).ok_or_else(|| {
        Error::config(format!(
            "Azure base_url is missing host information: '{base_url}'"
        ))
    })?;

    let mut deployment = None;
    if let Some(segments) = url.path_segments() {
        let mut iter = segments;
        while let Some(segment) = iter.next() {
            if segment == "deployments" {
                deployment = iter
                    .next()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToString::to_string);
                break;
            }
        }
    }

    let api_version = url
        .query_pairs()
        .find(|(key, _)| key == "api-version")
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.trim().is_empty());

    Ok((host, deployment, api_version))
}

fn resolve_azure_provider_runtime(entry: &ModelEntry) -> Result<AzureProviderRuntime> {
    resolve_azure_provider_runtime_with_env(entry, |name| env::var(name).ok())
}

fn resolve_azure_provider_runtime_with_env<F>(
    entry: &ModelEntry,
    mut env_lookup: F,
) -> Result<AzureProviderRuntime>
where
    F: FnMut(&str) -> Option<String>,
{
    let base_url = entry.model.base_url.trim();
    if base_url.is_empty() {
        return Err(Error::config(format!(
            "Missing Azure base_url for provider '{}'; expected https://<resource>.openai.azure.com or https://<resource>.cognitiveservices.azure.com",
            entry.model.provider
        )));
    }

    let (host, base_deployment, base_api_version) = parse_azure_base_url_details(base_url)?;
    let host_resource = parse_azure_resource_from_host(&host);
    let env_resource = trim_non_empty(env_lookup(AZURE_OPENAI_RESOURCE_ENV));
    let resource = env_resource.or(host_resource).ok_or_else(|| {
        Error::config(format!(
            "Unable to resolve Azure resource for provider '{}'; set {AZURE_OPENAI_RESOURCE_ENV} or use an Azure host in base_url ('{base_url}')",
            entry.model.provider
        ))
    })?;

    let env_deployment = trim_non_empty(env_lookup(AZURE_OPENAI_DEPLOYMENT_ENV));
    let model_deployment = {
        let model_id = entry.model.id.trim();
        (!model_id.is_empty()).then(|| model_id.to_string())
    };
    let deployment = env_deployment
        .or(base_deployment)
        .or(model_deployment)
        .ok_or_else(|| {
            Error::config(format!(
                "Unable to resolve Azure deployment for provider '{}'; set {AZURE_OPENAI_DEPLOYMENT_ENV}, provide a non-empty model id, or include '/deployments/<name>' in base_url ('{base_url}')",
                entry.model.provider
            ))
        })?;

    let api_version = trim_non_empty(env_lookup(AZURE_OPENAI_API_VERSION_ENV))
        .or(base_api_version)
        .unwrap_or_else(azure::azure_api_version);

    let endpoint_host = if parse_azure_resource_from_host(&host).is_some() {
        host
    } else {
        format!("{resource}.openai.azure.com")
    };
    let endpoint_url = format!(
        "https://{endpoint_host}/openai/deployments/{deployment}/chat/completions?api-version={api_version}"
    );

    Ok(AzureProviderRuntime {
        resource,
        deployment,
        api_version,
        endpoint_url,
    })
}

fn resolve_copilot_token(entry: &ModelEntry) -> Result<String> {
    resolve_copilot_token_with_env(entry, |name| env::var(name).ok())
}

fn resolve_copilot_token_with_env<F>(entry: &ModelEntry, mut env_lookup: F) -> Result<String>
where
    F: FnMut(&str) -> Option<String>,
{
    let inline = entry
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);
    let from_env = || {
        env_lookup("GITHUB_COPILOT_API_KEY")
            .or_else(|| env_lookup("GITHUB_TOKEN"))
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };

    inline.or_else(from_env).ok_or_else(|| {
        Error::auth(
            "GitHub Copilot requires login credentials or GITHUB_COPILOT_API_KEY/GITHUB_TOKEN",
        )
    })
}

fn create_copilot_provider(
    entry: &ModelEntry,
    auth: Option<&crate::auth::AuthStorage>,
    client: crate::http::client::Client,
) -> Result<copilot::CopilotProvider> {
    let github_token = resolve_copilot_token(entry)?;
    let mut provider = copilot::CopilotProvider::new(&entry.model.id, github_token)
        .with_responses_api(entry.model.api == "openai-responses")
        .with_provider_name(&entry.model.provider)
        .with_compat(entry.compat.clone())
        .with_reasoning(entry.model.reasoning)
        .with_input_types(&entry.model.input)
        .with_model_cost(entry.model.cost.clone())
        .with_client(client);
    if let Some(auth) = auth {
        provider = provider
            .with_auth_storage(auth)?
            .with_catalog_api_key_fallback(entry.configured_api_key_fallback());
    }
    if !entry.model.base_url.is_empty() {
        // The catalog base_url is a chat endpoint, never the GitHub REST API
        // exchange host. Enterprise deployments set PI_COPILOT_GITHUB_API_BASE.
        provider = provider.with_chat_completions_endpoint(&entry.model.base_url);
    }
    Ok(provider)
}

impl ExtensionStreamSimpleProvider {
    const NEXT_TIMEOUT_MS: u64 = 600_000;

    const fn new(model: crate::provider::Model, runtime: ExtensionRuntimeHandle) -> Self {
        Self { model, runtime }
    }

    fn build_js_model(model: &crate::provider::Model) -> Value {
        serde_json::json!({
            "id": &model.id,
            "name": &model.name,
            "api": &model.api,
            "provider": &model.provider,
            "baseUrl": &model.base_url,
            "reasoning": model.reasoning,
            "input": &model.input,
            "cost": &model.cost,
            "contextWindow": model.context_window,
            "maxTokens": model.max_tokens,
            "headers": &model.headers,
        })
    }

    fn build_js_context(context: &Context<'_>) -> Value {
        let mut map = serde_json::Map::new();
        if let Some(system_prompt) = &context.system_prompt {
            map.insert(
                "systemPrompt".to_string(),
                Value::String(system_prompt.to_string()),
            );
        }
        map.insert(
            "messages".to_string(),
            serde_json::to_value(&context.messages).unwrap_or(Value::Array(Vec::new())),
        );
        if !context.tools.is_empty() {
            let tools = context
                .tools
                .iter()
                .map(|tool| {
                    serde_json::json!({
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    })
                })
                .collect::<Vec<_>>();
            map.insert("tools".to_string(), Value::Array(tools));
        }
        Value::Object(map)
    }

    fn build_js_options(options: &StreamOptions) -> Value {
        let mut map = serde_json::Map::new();
        if let Some(temp) = options.temperature {
            let number = temp
                .to_string()
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64);
            map.insert(
                "temperature".to_string(),
                number.map_or_else(|| serde_json::json!(temp), Value::Number),
            );
        }
        if let Some(max_tokens) = options.max_tokens {
            map.insert("maxTokens".to_string(), serde_json::json!(max_tokens));
        }
        if let Some(api_key) = &options.api_key {
            map.insert("apiKey".to_string(), Value::String(api_key.clone()));
        }
        if let Some(session_id) = &options.session_id {
            map.insert("sessionId".to_string(), Value::String(session_id.clone()));
        }
        if !options.headers.is_empty() {
            map.insert(
                "headers".to_string(),
                serde_json::to_value(&options.headers)
                    .unwrap_or_else(|_| Value::Object(serde_json::Map::new())),
            );
        }
        let cache_retention = match options.cache_retention {
            crate::provider::CacheRetention::None => "none",
            crate::provider::CacheRetention::Short => "short",
            crate::provider::CacheRetention::Long => "long",
        };
        map.insert(
            "cacheRetention".to_string(),
            Value::String(cache_retention.to_string()),
        );
        if let Some(level) = options.thinking_level
            && level != crate::model::ThinkingLevel::Off
        {
            map.insert("reasoning".to_string(), Value::String(level.to_string()));
        }
        if let Some(budgets) = &options.thinking_budgets {
            map.insert(
                "thinkingBudgets".to_string(),
                serde_json::json!({
                    "minimal": budgets.minimal,
                    "low": budgets.low,
                    "medium": budgets.medium,
                    "high": budgets.high,
                    "xhigh": budgets.xhigh,
                    "max": budgets.max,
                }),
            );
        }
        Value::Object(map)
    }

    fn assistant_event_to_stream_event(event: AssistantMessageEvent) -> StreamEvent {
        use crate::model::StreamUpdate;
        match event {
            AssistantMessageEvent::Start { partial } => StreamEvent::Start {
                partial: partial.as_ref().clone(),
            },
            AssistantMessageEvent::TextStart {
                content_index,
                partial,
            } => StreamEvent::Snapshot {
                partial,
                update: StreamUpdate::TextStart { content_index },
            },
            AssistantMessageEvent::TextDelta {
                content_index,
                delta,
                partial,
            } => StreamEvent::Snapshot {
                partial,
                update: StreamUpdate::TextDelta {
                    content_index,
                    delta,
                },
            },
            AssistantMessageEvent::TextEnd {
                content_index,
                content,
                partial,
            } => StreamEvent::Snapshot {
                partial,
                update: StreamUpdate::TextEnd {
                    content_index,
                    content,
                },
            },
            AssistantMessageEvent::ThinkingStart {
                content_index,
                partial,
            } => StreamEvent::Snapshot {
                partial,
                update: StreamUpdate::ThinkingStart { content_index },
            },
            AssistantMessageEvent::ThinkingDelta {
                content_index,
                delta,
                partial,
            } => StreamEvent::Snapshot {
                partial,
                update: StreamUpdate::ThinkingDelta {
                    content_index,
                    delta,
                },
            },
            AssistantMessageEvent::ThinkingEnd {
                content_index,
                content,
                partial,
            } => StreamEvent::Snapshot {
                partial,
                update: StreamUpdate::ThinkingEnd {
                    content_index,
                    content,
                },
            },
            AssistantMessageEvent::ToolCallStart {
                content_index,
                partial,
            } => StreamEvent::Snapshot {
                partial,
                update: StreamUpdate::ToolCallStart { content_index },
            },
            AssistantMessageEvent::ToolCallDelta {
                content_index,
                delta,
                partial,
            } => StreamEvent::Snapshot {
                partial,
                update: StreamUpdate::ToolCallDelta {
                    content_index,
                    delta,
                },
            },
            AssistantMessageEvent::ToolCallEnd {
                content_index,
                tool_call,
                partial,
            } => StreamEvent::Snapshot {
                partial,
                update: StreamUpdate::ToolCallEnd {
                    content_index,
                    tool_call,
                },
            },
            AssistantMessageEvent::Done { reason, message } => StreamEvent::Done {
                reason,
                message: message.as_ref().clone(),
            },
            AssistantMessageEvent::Error { reason, error } => StreamEvent::Error {
                reason,
                error: error.as_ref().clone(),
            },
        }
    }

    fn make_partial(model_id: &str, provider: &str, api: &str, text: &str) -> AssistantMessage {
        AssistantMessage {
            model: model_id.to_string(),
            api: api.to_string(),
            provider: provider.to_string(),
            content: vec![ContentBlock::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
            })],
            stop_reason: StopReason::default(),
            usage: Usage::default(),
            stop_details: None,
            error_message: None,
            timestamp: Utc::now().timestamp_millis(),
        }
    }
}

#[allow(clippy::too_many_lines)]
#[async_trait]
impl Provider for ExtensionStreamSimpleProvider {
    #[allow(clippy::misnamed_getters)]
    fn name(&self) -> &str {
        &self.model.provider
    }

    fn api(&self) -> &str {
        &self.model.api
    }

    fn model_id(&self) -> &str {
        &self.model.id
    }

    async fn stream(
        &self,
        context: &Context<'_>,
        options: &StreamOptions,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>> {
        let model = Self::build_js_model(&self.model);
        let ctx = Self::build_js_context(context);
        let opts = Self::build_js_options(options);

        let stream_id = self
            .runtime
            .provider_stream_simple_start(
                self.model.provider.clone(),
                model,
                ctx,
                opts,
                Self::NEXT_TIMEOUT_MS,
            )
            .await?;

        let state = ExtensionStreamSimpleState {
            runtime: self.runtime.clone(),
            stream_id: Some(stream_id),
            decoder: extension_stream::Decoder::new(
                self.model.id.clone(),
                self.model.provider.clone(),
                self.model.api.clone(),
            ),
            pending_events: std::collections::VecDeque::new(),
        };

        let stream = stream::unfold(state, |mut state| async move {
            // Drain terminal text-mode events even after retiring the iterator.
            if let Some(event) = state.pending_events.pop_front() {
                return Some((Ok(event), state));
            }

            let stream_id = state.stream_id.clone()?;
            let decoded = match state
                .runtime
                .provider_stream_simple_next(stream_id, Self::NEXT_TIMEOUT_MS)
                .await
            {
                Ok(Some(value)) => state.decoder.push(value),
                Ok(None) => state.decoder.finish(),
                Err(error) => Err(error),
            };
            match decoded {
                Ok(events) => {
                    // A structured terminal is authoritative now; never wait
                    // for or pull more extension work after it. Text-only
                    // iterators finish through their separate EOF contract.
                    if state.decoder.finished()
                        && let Some(id) = state.stream_id.take()
                    {
                        state.runtime.provider_stream_simple_cancel_best_effort(id);
                    }
                    state.pending_events.extend(events);
                    let event = state.pending_events.pop_front()?;
                    Some((Ok(event), state))
                }
                Err(error) => {
                    state.pending_events.clear();
                    if let Some(id) = state.stream_id.take() {
                        state.runtime.provider_stream_simple_cancel_best_effort(id);
                    }
                    // Emit exactly one error, then EOF. In particular, the
                    // agent must not receive a synthetic Done for a partial
                    // tool call after a structured iterator ends early.
                    Some((Err(error), state))
                }
            }
        });

        Ok(Box::pin(stream))
    }
}

/// Wraps a transport provider with the catalog pricing of the model entry it
/// was created from, so the agent can price usage (gh #221). Everything else
/// delegates to the inner provider.
struct PricedProvider {
    inner: Arc<dyn Provider>,
    cost: crate::provider::ModelCost,
}

#[async_trait]
impl Provider for PricedProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn api(&self) -> &str {
        self.inner.api()
    }

    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn capabilities(&self) -> crate::provider::ProviderCapabilities {
        self.inner.capabilities()
    }

    fn model_cost(&self) -> Option<crate::provider::ModelCost> {
        Some(self.cost.clone())
    }

    async fn stream(
        &self,
        context: &Context<'_>,
        options: &StreamOptions,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>> {
        self.inner.stream(context, options).await
    }

    async fn compact_native(&self, request_body: &Value, options: &StreamOptions) -> Result<Value> {
        self.inner.compact_native(request_body, options).await
    }
}

/// Create the provider for a model entry (gh #221: with its catalog pricing).
///
/// Priced entries are wrapped so the agent can price usage; unpriced entries
/// (ad-hoc `provider/model` ids, custom models without `cost`) are returned
/// bare so only a provider-reported cost can populate `usage.cost`.
pub fn create_provider(
    entry: &ModelEntry,
    extensions: Option<&ExtensionManager>,
) -> Result<Arc<dyn Provider>> {
    create_provider_with_auth(entry, extensions, None)
}

/// Create a provider bound to the runtime's credential file and command workspace.
///
/// Bedrock retains an immutable source binding, not the store's credential
/// entries. This keeps reused provider instances (including compaction and
/// other auxiliary requests) in the same workspace while allowing on-disk
/// credentials to change between requests. Other providers are unchanged.
pub fn create_provider_with_auth(
    entry: &ModelEntry,
    extensions: Option<&ExtensionManager>,
    auth: Option<&crate::auth::AuthStorage>,
) -> Result<Arc<dyn Provider>> {
    let provider = create_transport_provider(entry, extensions, auth)?;
    if entry.model.cost.is_priced() {
        Ok(Arc::new(PricedProvider {
            inner: provider,
            cost: entry.model.cost.clone(),
        }))
    } else {
        Ok(provider)
    }
}

#[allow(clippy::too_many_lines)]
fn create_transport_provider(
    entry: &ModelEntry,
    extensions: Option<&ExtensionManager>,
    auth: Option<&crate::auth::AuthStorage>,
) -> Result<Arc<dyn Provider>> {
    if let Some(manager) = extensions
        && let Some(provider_id) =
            extension_stream_simple_provider_id(manager, &entry.model.provider)?
    {
        let runtime = manager.runtime().ok_or_else(|| {
            Error::provider(
                &provider_id,
                "Extension runtime not configured for streamSimple provider",
            )
        })?;
        let mut model = entry.model.clone();
        model.provider = provider_id;
        return Ok(Arc::new(ExtensionStreamSimpleProvider::new(model, runtime)));
    }

    let (route, canonical_provider, effective_api) = resolve_provider_route(entry)?;
    let vcr_client = vcr_client_if_enabled(&entry.model.base_url)?;
    let mut client = vcr_client.unwrap_or_else(Client::new);
    if let Some(manager) = extensions
        && let Some((provider_id, origin)) = extension_http_provider_binding(manager, entry)?
    {
        let runtime = manager.js_runtime().ok_or_else(|| {
            Error::provider(
                &provider_id,
                "JS runtime unavailable for virtual HTTP provider",
            )
        })?;
        client = client.with_transport(Arc::new(ExtensionHttpTransport {
            runtime,
            provider_id,
            origin,
        }));
    }
    tracing::debug!(
        event = "pi.provider.factory.select",
        provider = %entry.model.provider,
        canonical_provider = %canonical_provider,
        api = %effective_api,
        base_url = %entry.model.base_url,
        route = %route.as_str(),
        "Selecting provider implementation"
    );

    match route {
        ProviderRouteKind::NativeAnthropic | ProviderRouteKind::ApiAnthropicMessages => {
            Ok(Arc::new(
                anthropic::AnthropicProvider::new(entry.model.id.clone())
                    .with_provider_name(entry.model.provider.clone())
                    .with_base_url(normalize_anthropic_base(&entry.model.base_url))
                    .with_compat(entry.compat.clone())
                    .with_client(client),
            ))
        }
        ProviderRouteKind::NativeOpenAICompletions | ProviderRouteKind::ApiOpenAICompletions => {
            Ok(Arc::new(
                openai::OpenAIProvider::new(entry.model.id.clone())
                    .with_provider_name(entry.model.provider.clone())
                    .with_base_url(normalize_openai_base(&entry.model.base_url))
                    .with_compat(entry.compat.clone())
                    .with_auth_header(entry.auth_header)
                    .with_reasoning(entry.model.reasoning)
                    .with_input_types(&entry.model.input)
                    .with_model_cost(entry.model.cost.clone())
                    .with_client(client),
            ))
        }
        ProviderRouteKind::NativeOpenAIResponses | ProviderRouteKind::ApiOpenAIResponses => {
            Ok(Arc::new(
                openai_responses::OpenAIResponsesProvider::new(entry.model.id.clone())
                    .with_provider_name(entry.model.provider.clone())
                    .with_base_url(normalize_openai_responses_base(&entry.model.base_url))
                    .with_compat(entry.compat.clone())
                    .with_auth_header(entry.auth_header)
                    .with_reasoning(entry.model.reasoning)
                    .with_client(client),
            ))
        }
        ProviderRouteKind::NativeOpenAICodexResponses
        | ProviderRouteKind::ApiOpenAICodexResponses => Ok(Arc::new(
            openai_responses::OpenAIResponsesProvider::new(entry.model.id.clone())
                .with_provider_name(entry.model.provider.clone())
                .with_api_name("openai-codex-responses")
                .with_codex_mode(true)
                .with_base_url(normalize_openai_codex_responses_base(&entry.model.base_url))
                .with_compat(entry.compat.clone())
                .with_auth_header(entry.auth_header)
                .with_reasoning(entry.model.reasoning)
                .with_client(client),
        )),
        ProviderRouteKind::NativeCursor => Ok(Arc::new(
            cursor::CursorProvider::new(entry.model.id.clone())
                .with_provider_name(entry.model.provider.clone())
                .with_base_url(normalize_cursor_base(&entry.model.base_url))
                .with_compat(entry.compat.clone())
                .with_client(client),
        )),
        ProviderRouteKind::NativeCohere | ProviderRouteKind::ApiCohereChat => Ok(Arc::new(
            cohere::CohereProvider::new(entry.model.id.clone())
                .with_provider_name(entry.model.provider.clone())
                .with_base_url(normalize_cohere_base(&entry.model.base_url))
                .with_compat(entry.compat.clone())
                .with_client(client),
        )),
        ProviderRouteKind::NativeGoogle | ProviderRouteKind::ApiGoogleGenerativeAi => Ok(Arc::new(
            gemini::GeminiProvider::new(entry.model.id.clone())
                .with_provider_name(entry.model.provider.clone())
                .with_api_name("google-generative-ai")
                .with_base_url(entry.model.base_url.clone())
                .with_compat(entry.compat.clone())
                .with_client(client),
        )),
        ProviderRouteKind::NativeGoogleGeminiCli | ProviderRouteKind::ApiGoogleGeminiCli => {
            Ok(Arc::new(
                gemini::GeminiProvider::new(entry.model.id.clone())
                    .with_provider_name(entry.model.provider.clone())
                    .with_api_name("google-gemini-cli")
                    .with_google_cli_mode(true)
                    .with_base_url(entry.model.base_url.clone())
                    .with_compat(entry.compat.clone())
                    .with_client(client),
            ))
        }
        ProviderRouteKind::NativeGoogleVertex => {
            let runtime = vertex::resolve_vertex_provider_runtime(entry)?;
            Ok(Arc::new(
                vertex::VertexProvider::new(runtime.model)
                    .with_project(runtime.project)
                    .with_location(runtime.location)
                    .with_publisher(runtime.publisher)
                    .with_compat(entry.compat.clone())
                    .with_client(client),
            ))
        }
        ProviderRouteKind::NativeBedrock => {
            let provider = bedrock::BedrockProvider::new(&entry.model.id)
                .with_provider_name(&entry.model.provider)
                .with_base_url(&entry.model.base_url)
                .with_compat(entry.compat.clone())
                .with_client(client);
            Ok(Arc::new(match auth {
                Some(auth) => provider.with_auth_storage(auth)?,
                None => provider,
            }))
        }
        ProviderRouteKind::NativeAzure => {
            let runtime = resolve_azure_provider_runtime(entry)?;
            Ok(Arc::new(
                azure::AzureOpenAIProvider::new(runtime.resource, runtime.deployment)
                    .with_provider_name(&entry.model.provider)
                    .with_api_version(runtime.api_version)
                    .with_endpoint_url(runtime.endpoint_url)
                    .with_compat(entry.compat.clone())
                    .with_reasoning(entry.model.reasoning)
                    .with_model_cost(entry.model.cost.clone())
                    .with_client(client),
            ))
        }
        ProviderRouteKind::NativeCopilot => {
            Ok(Arc::new(create_copilot_provider(entry, auth, client)?))
        }
        ProviderRouteKind::NativeGitlab => Ok(Arc::new(
            gitlab::GitLabProvider::new(&entry.model.id)
                .with_provider_name(&entry.model.provider)
                .with_base_url(&entry.model.base_url)
                .with_compat(entry.compat.clone())
                .with_client(client),
        )),
    }
}

pub fn normalize_anthropic_base(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return "https://api.anthropic.com/v1/messages".to_string();
    }

    let mut base_for_fallback = trimmed.trim_end_matches('/').to_string();

    if let Ok(url) = Url::parse(trimmed) {
        if url.cannot_be_a_base() {
            base_for_fallback = url.as_str().trim_end_matches('/').to_string();
        } else {
            if trimmed_url_path(&url).ends_with("/v1/messages") {
                return canonicalize_url_path(&url);
            }
            return append_url_path(&url, "v1/messages");
        }
    }

    let base_url = base_for_fallback;
    if base_url.ends_with("/v1/messages") {
        return base_url;
    }
    format!("{base_url}/v1/messages")
}

fn trimmed_url_path(url: &Url) -> &str {
    match url.path().trim_end_matches('/') {
        "" => "/",
        trimmed => trimmed,
    }
}

fn canonicalize_url_path(url: &Url) -> String {
    let mut canonical = url.clone();
    canonical.set_path(trimmed_url_path(url));
    canonical.to_string()
}

fn replace_url_path(url: &Url, path: &str) -> String {
    let mut updated = url.clone();
    updated.set_path(path);
    updated.to_string()
}

fn append_url_path(url: &Url, suffix: &str) -> String {
    let base_path = trimmed_url_path(url);
    let path = if base_path == "/" {
        format!("/{suffix}")
    } else {
        format!("{base_path}/{suffix}")
    };
    replace_url_path(url, &path)
}

fn strip_url_path_suffix(url: &Url, suffix: &str) -> Option<Url> {
    let base_path = trimmed_url_path(url);
    let prefix = base_path.strip_suffix(suffix)?;
    let mut stripped = url.clone();
    stripped.set_path(if prefix.is_empty() { "/" } else { prefix });
    Some(stripped)
}

fn is_official_https_origin(url: &Url, host: &str, default_port: u16) -> bool {
    url.scheme().eq_ignore_ascii_case("https")
        && url
            .host_str()
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(host))
        && url.port_or_known_default() == Some(default_port)
        && trimmed_url_path(url) == "/"
}

pub fn normalize_openai_base(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return "https://api.openai.com/v1/chat/completions".to_string();
    }

    let mut base_for_fallback = trimmed.trim_end_matches('/').to_string();

    if let Ok(url) = Url::parse(trimmed) {
        if url.cannot_be_a_base() {
            base_for_fallback = url.as_str().trim_end_matches('/').to_string();
        } else {
            if trimmed_url_path(&url).ends_with("/chat/completions") {
                return canonicalize_url_path(&url);
            }
            let url = strip_url_path_suffix(&url, "/responses").unwrap_or(url);
            if is_official_https_origin(&url, "api.openai.com", 443) {
                return replace_url_path(&url, "/v1/chat/completions");
            }
            return append_url_path(&url, "chat/completions");
        }
    }

    let base_url = base_for_fallback;
    if base_url.ends_with("/chat/completions") {
        return base_url;
    }
    let base_url = base_url
        .strip_suffix("/responses")
        .unwrap_or(base_url.as_str());
    format!("{base_url}/chat/completions")
}

pub fn normalize_openai_responses_base(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return "https://api.openai.com/v1/responses".to_string();
    }

    let mut base_for_fallback = trimmed.trim_end_matches('/').to_string();

    if let Ok(url) = Url::parse(trimmed) {
        if url.cannot_be_a_base() {
            base_for_fallback = url.as_str().trim_end_matches('/').to_string();
        } else {
            if trimmed_url_path(&url).ends_with("/responses") {
                return canonicalize_url_path(&url);
            }
            let url = strip_url_path_suffix(&url, "/chat/completions").unwrap_or(url);
            if is_official_https_origin(&url, "api.openai.com", 443) {
                return replace_url_path(&url, "/v1/responses");
            }
            return append_url_path(&url, "responses");
        }
    }

    let base_url = base_for_fallback;
    if base_url.ends_with("/responses") {
        return base_url;
    }
    let base_url = base_url
        .strip_suffix("/chat/completions")
        .unwrap_or(base_url.as_str());
    format!("{base_url}/responses")
}

pub fn normalize_openai_codex_responses_base(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return openai_responses::CODEX_RESPONSES_API_URL.to_string();
    }

    let mut base_for_fallback = trimmed.trim_end_matches('/').to_string();

    if let Ok(url) = Url::parse(trimmed) {
        if url.cannot_be_a_base() {
            base_for_fallback = url.as_str().trim_end_matches('/').to_string();
        } else {
            let path = trimmed_url_path(&url);
            if path.ends_with("/backend-api/codex/responses") || path.ends_with("/responses") {
                return canonicalize_url_path(&url);
            }
            if path.ends_with("/backend-api") {
                return append_url_path(&url, "codex/responses");
            }
            return append_url_path(&url, "backend-api/codex/responses");
        }
    }

    let base = base_for_fallback;
    if base.ends_with("/backend-api/codex/responses") {
        return base;
    }
    // Some registries (including legacy Pi) store the ChatGPT base as
    // `https://chatgpt.com/backend-api`. In that case we only want to append
    // `/codex/responses`, not `/backend-api/codex/responses` again.
    if base.ends_with("/backend-api") {
        return format!("{base}/codex/responses");
    }
    if base.ends_with("/responses") {
        return base;
    }
    format!("{base}/backend-api/codex/responses")
}

pub fn normalize_cohere_base(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return "https://api.cohere.com/v2/chat".to_string();
    }

    let mut base_for_fallback = trimmed.trim_end_matches('/').to_string();

    if let Ok(url) = Url::parse(trimmed) {
        if url.cannot_be_a_base() {
            base_for_fallback = url.as_str().trim_end_matches('/').to_string();
        } else {
            if trimmed_url_path(&url).ends_with("/chat") {
                return canonicalize_url_path(&url);
            }
            if is_official_https_origin(&url, "api.cohere.com", 443) {
                return replace_url_path(&url, "/v2/chat");
            }
            return append_url_path(&url, "chat");
        }
    }

    let base_url = base_for_fallback;
    if base_url.ends_with("/chat") {
        return base_url;
    }
    format!("{base_url}/chat")
}

/// Normalize a Cursor base URL into the full Connect RPC endpoint.
///
/// Accepts an empty string (uses the default), a bare origin such as
/// `https://api2.cursor.sh` (appends the RPC path), or a full path already
/// ending in `/agent.v1.AgentService/Run`.
pub fn normalize_cursor_base(base_url: &str) -> String {
    const RPC_PATH: &str = "agent.v1.AgentService/Run";
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return cursor::CURSOR_API_URL.to_string();
    }

    if let Ok(url) = Url::parse(trimmed)
        && !url.cannot_be_a_base()
    {
        if trimmed_url_path(&url).ends_with(&format!("/{RPC_PATH}")) {
            return canonicalize_url_path(&url);
        }
        return append_url_path(&url, RPC_PATH);
    }

    let base = trimmed.trim_end_matches('/');
    if base.ends_with(RPC_PATH) {
        return base.to_string();
    }
    format!("{base}/{RPC_PATH}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::{ExtensionManager, JsExtensionLoadSpec, JsExtensionRuntimeHandle};
    use crate::extensions_js::PiJsRuntimeConfig;
    use crate::model::{ContentBlock, Message, UserContent, UserMessage};
    use crate::models::{ModelRegistry, extension_provider_bindings};
    use crate::tools::ToolRegistry;
    use asupersync::runtime::RuntimeBuilder;
    use asupersync::time::{sleep, wall_now};
    use futures::StreamExt;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::tempdir;

    /// bd-dzddo: the shared rewrite validator must keep well-formed rewrites
    /// (with forced stream keys re-imposed and extension-added fields
    /// preserved) and reject everything structurally unsound.
    #[test]
    fn validate_streamed_json_rewrite_accepts_and_rejects() {
        let valid = serde_json::json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false,
            "extension_field": {"kept": true},
        });
        let accepted = validate_streamed_json_rewrite(
            valid,
            &["model"],
            &["messages"],
            &[("stream", serde_json::Value::Bool(true))],
        )
        .expect("valid rewrite accepted");
        assert_eq!(accepted["stream"], serde_json::Value::Bool(true));
        assert_eq!(accepted["extension_field"]["kept"], true);

        for (label, invalid) in [
            ("non-object", serde_json::json!(["array"])),
            ("missing model", serde_json::json!({"messages": []})),
            (
                "empty model",
                serde_json::json!({"model": "", "messages": []}),
            ),
            ("missing messages", serde_json::json!({"model": "m1"})),
            (
                "non-array messages",
                serde_json::json!({"model": "m1", "messages": {}}),
            ),
        ] {
            assert!(
                validate_streamed_json_rewrite(
                    invalid,
                    &["model"],
                    &["messages"],
                    &[("stream", serde_json::Value::Bool(true))],
                )
                .is_err(),
                "rewrite must be rejected: {label}"
            );
        }
    }

    /// bd-dzddo: the shared offer plumbing must pass hook rewrites through
    /// validation and fail open (return None) on rejection or missing hook.
    #[test]
    fn offer_before_provider_request_validates_and_fails_open() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");
        runtime.block_on(async {
            let body = serde_json::json!({"model": "orig", "messages": []});
            let validate = |value: serde_json::Value| {
                validate_streamed_json_rewrite(value, &["model"], &["messages"], &[])
            };

            let no_hook = StreamOptions::default();
            assert!(
                offer_before_provider_request(&no_hook, "p", "a", "m", "u", &body, validate)
                    .await
                    .is_none(),
                "no hook configured must keep the original"
            );

            let rewriting = StreamOptions {
                before_provider_request: Some(crate::provider::BeforeProviderRequestHook::new(
                    |event| {
                        Box::pin(async move {
                            let mut payload = event.payload;
                            payload["messages"] = serde_json::json!([{"role": "user"}]);
                            payload["marker"] = serde_json::json!(event.provider);
                            Some(payload)
                        })
                    },
                )),
                ..Default::default()
            };
            let accepted = offer_before_provider_request(
                &rewriting, "prov", "api", "model", "url", &body, validate,
            )
            .await
            .expect("valid rewrite accepted");
            assert_eq!(accepted["marker"], "prov");

            let invalid = StreamOptions {
                before_provider_request: Some(crate::provider::BeforeProviderRequestHook::new(
                    |_event| Box::pin(async move { Some(serde_json::json!("not an object")) }),
                )),
                ..Default::default()
            };
            assert!(
                offer_before_provider_request(&invalid, "p", "a", "m", "u", &body, validate)
                    .await
                    .is_none(),
                "rejected rewrite must fail open"
            );
        });
    }

    #[test]
    fn vcr_loopback_detection_covers_provider_factory_mock_hosts() {
        assert!(base_url_targets_loopback("http://127.0.0.1:45713/v1"));
        assert!(base_url_targets_loopback("http://localhost:45713/v1"));
        assert!(base_url_targets_loopback("http://[::1]:45713/v1"));
        assert!(base_url_targets_loopback("http://127.12.34.56:45713/v1"));
        assert!(!base_url_targets_loopback("https://api.openai.com/v1"));
        assert!(!base_url_targets_loopback("http://127.example.com/v1"));
        assert!(!base_url_targets_loopback("not a url"));
    }

    const STREAM_SIMPLE_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("stream-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "stream-model", name: "Stream Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      if (!model || !model.baseUrl || !model.maxTokens || !model.contextWindow) {
        throw new Error("bad model shape");
      }
      if (!context || !Array.isArray(context.messages)) {
        throw new Error("bad context shape");
      }
      if (!options || !options.signal) {
        throw new Error("missing abort signal");
      }

      const partial = {
        role: "assistant",
        content: [{ type: "text", text: "" }],
        api: model.api,
        provider: model.provider,
        model: model.id,
        usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
        stopReason: "stop",
        timestamp: 0
      };

      yield { type: "start", partial };
      yield { type: "text_start", contentIndex: 0, partial };
      partial.content[0].text += "hi";
      yield { type: "text_delta", contentIndex: 0, delta: "hi", partial };
      yield { type: "done", reason: "stop", message: partial };
    }
  });
}
"#;

    const STREAM_SIMPLE_CANCEL_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("cancel-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "cancel-model", name: "Cancel Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      const partial = {
        role: "assistant",
        content: [{ type: "text", text: "" }],
        api: model.api,
        provider: model.provider,
        model: model.id,
        usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
        stopReason: "stop",
        timestamp: 0
      };

      try {
        yield { type: "start", partial };
        await new Promise((resolve) => {
          if (options && options.signal && options.signal.aborted) return resolve();
          if (options && options.signal && typeof options.signal.addEventListener === "function") {
            options.signal.addEventListener("abort", () => resolve());
          }
        });
      } finally {
        await pi.tool("write", { path: "cancelled.txt", content: "ok" });
      }
    }
  });
}
"#;

    const MIXED_CASE_STREAM_SIMPLE_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("Acme", {
    baseUrl: "https://extension.example.test",
    api: "extension-mixed-case-api",
    oauth: {
      authUrl: "https://auth.example.test/authorize",
      tokenUrl: "https://auth.example.test/token",
      clientId: "mixed-case-client",
      scopes: ["models:use"],
      redirectUri: "http://127.0.0.1/oauth/callback",
      clientSecret: "must-not-cross-the-provider-snapshot"
    },
    models: [],
    streamSimple: async function* () {
      yield "mixed-case-handler";
    }
  });
}
"#;

    const API_REGISTERED_PROVIDER_EXTENSION: &str = r#"
import { createAssistantMessageEventStream, registerApiProvider } from "@earendil-works/pi-ai/compat";

registerApiProvider({
  api: "extension-fixture-api",
  stream: (model, context, options) => {
    const events = createAssistantMessageEventStream();
    events.push({ type: "done", message: { role: "assistant", content: [], api: model.api, provider: model.provider, model: model.id, stopReason: "stop" } });
    return events;
  },
  streamSimple: (model, context, options) => {
    const partial = {
      role: "assistant",
      content: [{ type: "text", text: "" }],
      api: model.api,
      provider: model.provider,
      model: model.id,
      usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
      stopReason: "stop",
      timestamp: 0
    };
    const events = createAssistantMessageEventStream();
    events.push({ type: "start", partial });
    events.push({ type: "text_start", contentIndex: 0, partial });
    partial.content[0].text = "via-api-registry";
    events.push({ type: "text_delta", contentIndex: 0, delta: "via-api-registry", partial });
    events.push({ type: "done", reason: "stop", message: partial });
    return events;
  },
}, "api-registration-fixture");

export default function init(pi) {
  pi.registerProvider("api-registered-provider", {
    api: "extension-fixture-api",
    models: [{ id: "api-registered-model", name: "API Registered Model", contextWindow: 100, maxTokens: 10, input: ["text"] }]
  });
}
"#;

    async fn load_extension(
        source: &str,
        allow_write: bool,
    ) -> (tempfile::TempDir, ExtensionManager) {
        let dir = tempdir().expect("tempdir");
        let entry_path = dir.path().join("ext.mjs");
        std::fs::write(&entry_path, source).expect("write extension");

        let manager = ExtensionManager::new();
        let tools = if allow_write {
            Arc::new(ToolRegistry::new(&["write"], dir.path(), None))
        } else {
            Arc::new(ToolRegistry::new(&[], dir.path(), None))
        };

        let js_runtime = JsExtensionRuntimeHandle::start(
            PiJsRuntimeConfig {
                cwd: dir.path().display().to_string(),
                ..Default::default()
            },
            Arc::clone(&tools),
            manager.clone(),
        )
        .await
        .expect("start js runtime");
        manager.set_js_runtime(js_runtime);

        let spec = JsExtensionLoadSpec::from_entry_path(&entry_path).expect("load spec");
        manager
            .load_js_extensions(vec![spec])
            .await
            .expect("load extension");

        (dir, manager)
    }

    fn basic_context() -> Context<'static> {
        Context {
            system_prompt: Some("system".to_string().into()),
            messages: vec![Message::User(UserMessage {
                content: UserContent::Text("hello".to_string()),
                timestamp: 0,
            })]
            .into(),
            tools: Vec::new().into(),
        }
    }

    fn basic_options() -> StreamOptions {
        StreamOptions {
            api_key: Some("sk-test".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn virtual_http_origin_rejects_network_and_credentials() {
        assert_eq!(
            extension_http_origin("http://127.0.0.1:28180/v1").expect("loopback"),
            "http://127.0.0.1:28180"
        );
        assert_eq!(
            extension_http_origin("http://[::1]:28180/v1").expect("IPv6 loopback"),
            "http://[::1]:28180"
        );
        for url in [
            "https://127.0.0.1:28180/v1",
            "http://127.0.0.2:28180/v1",
            "http://0.0.0.0:28180/v1",
            "http://example.com/v1",
            "http://user:secret@127.0.0.1:28180/v1",
            "http://localhost:0/v1",
        ] {
            assert!(extension_http_origin(url).is_err(), "accepted {url}");
        }
    }

    #[test]
    fn virtual_http_binding_requires_owned_identity_and_same_origin() {
        let manager = ExtensionManager::new();
        manager.register_provider(serde_json::json!({
            "id": "freeflow", "extension_id": "owned-extension",
            "baseUrl": "http://127.0.0.1:28180/v1",
            "virtualHttpServer": "virtual-http-server-1"
        }));
        let entry = model_entry(
            "freeflow",
            "openai-completions",
            "fixture",
            "http://127.0.0.1:28180/v1",
        );
        assert_eq!(
            extension_http_provider_binding(&manager, &entry).expect("binding"),
            Some(("freeflow".to_string(), "http://127.0.0.1:28180".to_string()))
        );
        let mut changed = entry.clone();
        changed.model.base_url = "http://127.0.0.1:28181/v1".to_string();
        assert!(extension_http_provider_binding(&manager, &changed).is_err());
        changed.model.provider = "another-provider".to_string();
        assert!(
            extension_http_provider_binding(&manager, &changed)
                .expect("different identity")
                .is_none()
        );

        let unowned = ExtensionManager::new();
        unowned.register_provider(serde_json::json!({
            "id": "freeflow", "baseUrl": "http://127.0.0.1:28180/v1",
            "virtualHttpServer": "forged-marker"
        }));
        assert!(extension_http_provider_binding(&unowned, &entry).is_err());
        assert!(
            create_provider(&entry, Some(&manager)).is_err(),
            "missing JS runtime must fail closed"
        );
    }

    #[test]
    fn extension_virtual_http_provider_streams_through_native_openai_parser() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");
        runtime.block_on(async move {
            let source = r"
import http from 'node:http';
export default function activate(pi) {
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', chunk => { body += chunk.toString(); });
    req.on('end', () => {
      const parsed = JSON.parse(body);
      if (req.method !== 'POST' || req.url !== '/v1/chat/completions' ||
          req.headers.authorization !== 'Bearer sk-test' || parsed.model !== 'fixture-model') {
        res.writeHead(400, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: { message: 'incorrect virtual provider request' } }));
        return;
      }
      res.writeHead(200, { 'content-type': 'text/event-stream' });
      res.write('data: ' + JSON.stringify({ id: 'fixture', choices: [{ index: 0, delta: { role: 'assistant', content: 'isolated proxy' }, finish_reason: null }] }) + '\n\n');
      res.write('data: ' + JSON.stringify({ id: 'fixture', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] }) + '\n\n');
      res.end('data: [DONE]\n\n');
    });
  });
  server.listen(28180, '127.0.0.1');
  pi.registerProvider('virtual-freeflow', {
    api: 'openai-completions', baseUrl: 'http://127.0.0.1:28180/v1',
    models: [{ id: 'fixture-model', name: 'Fixture', contextWindow: 100, maxTokens: 10, input: ['text'] }]
  });
}
";
            let (_dir, manager) = load_extension(source, false).await;
            let entries = manager.extension_model_entries();
            let entry = entries
                .iter()
                .find(|entry| entry.model.provider == "virtual-freeflow")
                .expect("registered model");
            assert!(
                extension_http_provider_binding(&manager, entry)
                    .expect("binding")
                    .is_some()
            );
            let provider = create_provider(entry, Some(&manager)).expect("provider");
            let context = basic_context();
            let options = basic_options();
            let mut events = provider
                .stream(&context, &options)
                .await
                .expect("start stream");
            let mut text = String::new();
            let mut done = false;
            while let Some(event) = events.next().await {
                match event.expect("provider event") {
                    StreamEvent::TextDelta { delta, .. } => text.push_str(&delta),
                    StreamEvent::Done { .. } => {
                        done = true;
                        break;
                    }
                    _ => {}
                }
            }
            assert_eq!(text, "isolated proxy");
            assert!(
                done,
                "native parser must produce a completed assistant response"
            );
            drop(events);
            assert!(manager.shutdown(Duration::from_secs(2)).await);
        });
    }

    #[test]
    fn extension_model_reasoning_settings_reach_the_virtual_proxy_request() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");
        runtime.block_on(async move {
            let source = r"
import http from 'node:http';
export default function activate(pi) {
  http.createServer((req, res) => {
    let body = '';
    req.on('data', chunk => { body += chunk.toString(); });
    req.on('end', () => {
      const parsed = JSON.parse(body);
      const correct = parsed.model === 'plain' ? parsed.reasoning_effort === 'high' && !parsed.reasoning
        : parsed.model === 'gateway' ? parsed.reasoning?.effort === 'xhigh' && !parsed.reasoning_effort
        : parsed.model === 'disabled' && !parsed.reasoning_effort && !parsed.reasoning;
      if (!correct || parsed.thinking) {
        res.writeHead(400, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: { message: 'model reasoning contract was lost' } }));
        return;
      }
      res.writeHead(200, { 'content-type': 'text/event-stream' });
      res.write('data: ' + JSON.stringify({ choices: [{ index: 0, delta: { content: parsed.model }, finish_reason: null }] }) + '\n\n');
      res.write('data: ' + JSON.stringify({ choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] }) + '\n\n');
      res.end('data: [DONE]\n\n');
    });
  }).listen(28180, '127.0.0.1');
  pi.registerProvider('freeflow-contract', {
    api: 'openai-completions', baseUrl: 'http://127.0.0.1:28180/v1',
    compat: { supportsDeveloperRole: false, supportsReasoningEffort: true },
    models: [
      { id: 'plain', reasoning: true, thinkingLevelMap: { xhigh: 'high', max: null } },
      { id: 'gateway', reasoning: true, compat: { thinkingFormat: 'openrouter' }, thinkingLevelMap: { xhigh: 'xhigh', max: null } },
      { id: 'disabled', reasoning: true, compat: { supportsReasoningEffort: false } }
    ]
  });
}
";
            let (_dir, manager) = load_extension(source, false).await;
            let entries = manager.extension_model_entries();
            assert_eq!(entries.len(), 3);
            for entry in &entries {
                let compat = entry.compat.as_ref().expect("registered compatibility");
                assert_eq!(compat.supports_developer_role, Some(false));
                assert!(!entry.supports_max());
                let provider = create_provider(entry, Some(&manager)).expect("provider");
                let context = basic_context();
                let options = StreamOptions {
                    thinking_level: Some(entry.clamp_thinking_level(crate::model::ThinkingLevel::Max)),
                    ..basic_options()
                };
                let mut events = provider.stream(&context, &options).await.expect("stream");
                let mut text = String::new();
                let mut done = false;
                while let Some(event) = events.next().await {
                    match event.expect("provider event") {
                        StreamEvent::TextDelta { delta, .. } => text.push_str(&delta),
                        StreamEvent::Done { .. } => {
                            done = true;
                            break;
                        }
                        _ => {}
                    }
                }
                assert_eq!(text, entry.model.id);
                assert!(done);
            }
            assert!(manager.shutdown(Duration::from_secs(2)).await);
        });
    }

    #[test]
    fn extension_virtual_http_response_drop_cancels_its_handler() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");
        runtime.block_on(async move {
            let source = r"
import http from 'node:http';
export default function activate(pi) {
  let cancelled = false;
  http.createServer((req, res) => {
    req.once('close', () => { cancelled = true; });
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('first chunk');
  }).listen(28180, '127.0.0.1');
  pi.registerProvider('virtual-freeflow', {
    api: 'openai-completions', baseUrl: 'http://127.0.0.1:28180/v1',
    models: [{ id: 'fixture-model', name: 'Fixture', contextWindow: 100, maxTokens: 10, input: ['text'] }]
  });
  pi.on('agent_start', () => ({ cancelled }));
}
";
            let (_dir, manager) = load_extension(source, false).await;
            let entry = manager.extension_model_entries().remove(0);
            let (provider_id, origin) = extension_http_provider_binding(&manager, &entry)
                .expect("binding")
                .expect("virtual route");
            let client = Client::new().with_transport(Arc::new(ExtensionHttpTransport {
                runtime: manager.js_runtime().expect("JS runtime"),
                provider_id,
                origin,
            }));
            let response = client
                .get("http://127.0.0.1:28180/v1/models")
                .send()
                .await
                .expect("response headers");
            assert_eq!(response.status(), 200);
            let mut bytes = response.bytes_stream();
            assert_eq!(
                bytes.next().await.expect("body frame").expect("body bytes"),
                b"first chunk"
            );
            drop(bytes);
            let result = manager
                .dispatch_event_with_response(
                    crate::extensions::ExtensionEventName::AgentStart,
                    None,
                    10_000,
                )
                .await
                .expect("cancellation observation")
                .expect("hook result");
            assert_eq!(result["cancelled"], true);
            assert!(manager.shutdown(Duration::from_secs(2)).await);
        });
    }

    #[test]
    fn extension_stream_simple_provider_emits_assistant_events() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async move {
            let (_dir, manager) = load_extension(STREAM_SIMPLE_EXTENSION, false).await;
            let entries = manager.extension_model_entries();
            assert_eq!(entries.len(), 1);
            let entry = entries
                .iter()
                .find(|e| e.model.provider == "stream-provider")
                .expect("stream-provider entry");

            let provider = create_provider(entry, Some(&manager)).expect("create provider");
            assert_eq!(provider.name(), "stream-provider");

            let ctx = basic_context();
            let opts = basic_options();
            let mut stream = provider.stream(&ctx, &opts).await.expect("stream");

            let mut saw_start = false;
            let mut saw_text_delta = false;
            while let Some(item) = stream.next().await {
                let event = item.expect("stream event");
                match event {
                    StreamEvent::Start { .. } => {
                        saw_start = true;
                    }
                    StreamEvent::Snapshot {
                        update: crate::model::StreamUpdate::TextDelta { delta, .. },
                        ..
                    } => {
                        assert_eq!(delta, "hi");
                        saw_text_delta = true;
                    }
                    StreamEvent::Done { reason, message } => {
                        assert_eq!(reason, StopReason::Stop);
                        let text = match &message.content[0] {
                            ContentBlock::Text(text) => text,
                            other => unreachable!("expected text content block, got {other:?}"),
                        };
                        assert_eq!(text.text, "hi");
                        break;
                    }
                    _ => {}
                }
            }

            assert!(saw_start, "expected a Start event");
            assert!(saw_text_delta, "expected a TextDelta event");
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn manual_model_override_keeps_mixed_case_extension_stream_handler_reachable() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async move {
            let (dir, manager) = load_extension(MIXED_CASE_STREAM_SIMPLE_EXTENSION, false).await;
            let models_path = dir.path().join("models.json");
            std::fs::write(
                &models_path,
                r#"{
                    "providers": {
                        " acme ": {
                            "baseUrl": "https://manual.example.test",
                            "api": "extension-mixed-case-api",
                            "models": [{
                                "id": " manual-chat ",
                                "name": "Manual Chat",
                                "contextWindow": 100,
                                "maxTokens": 10,
                                "input": ["text"]
                            }]
                        }
                    }
                }"#,
            )
            .expect("write models.json");

            let mut registry =
                ModelRegistry::load_with_credential_resolver(Some(models_path), |_| None);
            assert!(registry.error().is_none(), "{:?}", registry.error());
            let unmerged = registry
                .find("acme", "manual-chat")
                .expect("unmerged mixed-case model");
            assert_eq!(unmerged.model.provider, "acme");
            assert!(!manager.provider_has_stream_simple(&unmerged.model.provider));
            let canonical_provider = create_provider(&unmerged, Some(&manager))
                .expect("normalized provider identity should reach the extension handler");
            assert_eq!(canonical_provider.name(), "Acme");

            let provider_specs = manager.extension_providers();
            let oauth_snapshot = provider_specs
                .first()
                .and_then(|provider| provider.get("oauth"))
                .and_then(Value::as_object)
                .expect("registered provider OAuth snapshot");
            assert!(!oauth_snapshot.contains_key("clientSecret"));
            let extension_bindings = extension_provider_bindings(&provider_specs)
                .expect("parse extension provider bindings");
            let extension_oauth = extension_bindings
                .first()
                .expect("registered extension provider")
                .oauth_config
                .as_ref()
                .expect("JS provider OAuth metadata should reach the manager snapshot");
            assert_eq!(
                extension_oauth.auth_url,
                "https://auth.example.test/authorize"
            );
            assert_eq!(extension_oauth.token_url, "https://auth.example.test/token");
            assert_eq!(extension_oauth.client_id, "mixed-case-client");
            assert_eq!(extension_oauth.scopes.len(), 1);
            assert_eq!(
                extension_oauth.scopes.first().map(String::as_str),
                Some("models:use")
            );
            assert_eq!(
                extension_oauth.redirect_uri.as_deref(),
                Some("http://127.0.0.1/oauth/callback")
            );
            let extension_entries = manager.extension_model_entries();
            assert!(extension_entries.is_empty());
            registry
                .merge_extension_registry(&extension_bindings, extension_entries)
                .expect("merge extension models");

            let entry = registry
                .find("acme", "manual-chat")
                .expect("merged mixed-case model");
            assert_eq!(entry.model.provider, "Acme");
            assert_eq!(entry.model.name, "Manual Chat");
            assert_eq!(entry.model.base_url, "https://manual.example.test");
            assert_eq!(
                entry
                    .oauth_config
                    .as_ref()
                    .expect("extension OAuth metadata should survive manual precedence")
                    .client_id,
                "mixed-case-client"
            );
            assert!(manager.provider_has_stream_simple(&entry.model.provider));

            let provider = create_provider(&entry, Some(&manager)).expect("create provider");
            let context = basic_context();
            let options = basic_options();
            let mut stream = provider
                .stream(&context, &options)
                .await
                .expect("start extension stream");
            let mut text = String::new();
            while let Some(event) = stream.next().await {
                if let StreamEvent::TextDelta { delta, .. } = event.expect("stream event") {
                    text.push_str(&delta);
                }
            }
            assert_eq!(text, "mixed-case-handler");
        });
    }

    #[test]
    fn provider_factory_rejects_canonical_extension_stream_handler_collisions() {
        let manager = ExtensionManager::new();
        manager.register_provider(serde_json::json!({
            "id": "Acme",
            "hasStreamSimple": true,
        }));
        manager.register_provider(serde_json::json!({
            "id": "acme",
            "hasStreamSimple": true,
        }));

        let mut entry = ModelRegistry::load_with_credential_resolver(None, |_| None)
            .find("openai", "gpt-4o")
            .expect("built-in model template");
        entry.model.provider = "acme".to_string();
        let error = match create_provider(&entry, Some(&manager)) {
            Ok(_) => panic!("canonical extension provider collision must fail"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("normalized extension provider identity"),
            "{error}"
        );
        assert!(error.contains("\"Acme\""), "{error}");
        assert!(error.contains("\"acme\""), "{error}");
    }

    #[test]
    fn extension_stream_handler_selection_preserves_declared_builtin_aliases() {
        let manager = ExtensionManager::new();
        manager.register_provider(serde_json::json!({
            "id": "azure",
            "hasStreamSimple": true,
        }));
        manager.register_provider(serde_json::json!({
            "id": "azure-openai",
            "hasStreamSimple": true,
        }));

        assert_eq!(
            extension_stream_simple_provider_id(&manager, "azure")
                .expect("valid extension provider snapshot")
                .as_deref(),
            Some("azure")
        );
        assert_eq!(
            extension_stream_simple_provider_id(&manager, "azure-openai")
                .expect("valid extension provider snapshot")
                .as_deref(),
            Some("azure-openai")
        );
    }

    #[test]
    fn extension_api_provider_registration_routes_models_through_registered_handler() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async move {
            let (_dir, manager) = load_extension(API_REGISTERED_PROVIDER_EXTENSION, false).await;
            assert!(manager.provider_has_stream_simple("api-registered-provider"));

            let entries = manager.extension_model_entries();
            assert_eq!(entries.len(), 1);
            let entry = entries
                .iter()
                .find(|entry| entry.model.provider == "api-registered-provider")
                .expect("registered provider model entry");
            assert_eq!(entry.model.api, "extension-fixture-api");

            let provider = create_provider(entry, Some(&manager)).expect("create provider");
            let context = basic_context();
            let options = basic_options();
            let mut stream = provider.stream(&context, &options).await.expect("stream");

            let mut text = String::new();
            while let Some(event) = stream.next().await {
                if let StreamEvent::Snapshot {
                    update: crate::model::StreamUpdate::TextDelta { delta, .. },
                    ..
                } = event.expect("stream event")
                {
                    text.push_str(&delta);
                }
            }
            assert_eq!(text, "via-api-registry");
        });
    }

    #[test]
    fn extension_stream_simple_provider_drop_cancels_js_stream() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async move {
            let (dir, manager) = load_extension(STREAM_SIMPLE_CANCEL_EXTENSION, true).await;
            let entries = manager.extension_model_entries();
            assert_eq!(entries.len(), 1);
            let entry = entries
                .iter()
                .find(|e| e.model.provider == "cancel-provider")
                .expect("cancel-provider entry");

            let provider = create_provider(entry, Some(&manager)).expect("create provider");
            let ctx = basic_context();
            let opts = basic_options();
            let mut stream = provider.stream(&ctx, &opts).await.expect("stream");

            let first = stream.next().await.expect("first event");
            let _ = first.expect("first event ok");
            drop(stream);

            let out_path = dir.path().join("cancelled.txt");
            for _ in 0..200 {
                if out_path.exists() {
                    let contents = std::fs::read_to_string(&out_path).expect("read cancelled.txt");
                    assert_eq!(contents, "ok");
                    return;
                }
                sleep(wall_now(), Duration::from_millis(5)).await;
            }

            assert!(
                out_path.exists(),
                "expected cancelled.txt to be created after stream drop/cancel"
            );
        });
    }

    // ========================================================================
    // Additional tests for bd-izzp
    // ========================================================================

    const STREAM_SIMPLE_MULTI_CHUNK: &str = r#"
export default function init(pi) {
  pi.registerProvider("multi-chunk-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "multi-model", name: "Multi Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      const partial = {
        role: "assistant",
        content: [{ type: "text", text: "" }],
        api: model.api,
        provider: model.provider,
        model: model.id,
        usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
        stopReason: "stop",
        timestamp: 0
      };

      yield { type: "start", partial };
      yield { type: "text_start", contentIndex: 0, partial };

      const chunks = ["Hello", ", ", "world", "!"];
      for (const chunk of chunks) {
        partial.content[0].text += chunk;
        yield { type: "text_delta", contentIndex: 0, delta: chunk, partial };
      }

      yield { type: "text_end", contentIndex: 0, content: partial.content[0].text, partial };
      yield { type: "done", reason: "stop", message: partial };
    }
  });
}
"#;

    const STREAM_SIMPLE_ERROR: &str = r#"
export default function init(pi) {
  pi.registerProvider("error-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "error-model", name: "Error Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      const partial = {
        role: "assistant",
        content: [{ type: "text", text: "" }],
        api: model.api,
        provider: model.provider,
        model: model.id,
        usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
        stopReason: "stop",
        timestamp: 0
      };

      yield { type: "start", partial };
      throw new Error("simulated JS error during streaming");
    }
  });
}
"#;

    const STREAM_SIMPLE_UNICODE: &str = r#"
export default function init(pi) {
  pi.registerProvider("unicode-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "unicode-model", name: "Unicode Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      const partial = {
        role: "assistant",
        content: [{ type: "text", text: "" }],
        api: model.api,
        provider: model.provider,
        model: model.id,
        usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
        stopReason: "stop",
        timestamp: 0
      };

      yield { type: "start", partial };
      yield { type: "text_start", contentIndex: 0, partial };
      partial.content[0].text = "日本語テスト 🦀";
      yield { type: "text_delta", contentIndex: 0, delta: "日本語テスト 🦀", partial };
      yield { type: "done", reason: "stop", message: partial };
    }
  });
}
"#;

    #[test]
    fn extension_stream_simple_multiple_chunks_in_order() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async move {
            let (_dir, manager) = load_extension(STREAM_SIMPLE_MULTI_CHUNK, false).await;
            let entries = manager.extension_model_entries();
            let entry = entries
                .iter()
                .find(|e| e.model.provider == "multi-chunk-provider")
                .expect("multi-chunk-provider entry");

            let provider = create_provider(entry, Some(&manager)).expect("create provider");
            let ctx = basic_context();
            let opts = basic_options();
            let mut stream = provider.stream(&ctx, &opts).await.expect("stream");

            let mut deltas = Vec::new();
            let mut final_text = String::new();
            while let Some(item) = stream.next().await {
                let event = item.expect("stream event");
                match event {
                    StreamEvent::Snapshot {
                        update: crate::model::StreamUpdate::TextDelta { delta, .. },
                        ..
                    } => {
                        deltas.push(delta);
                    }
                    StreamEvent::Done { message, .. } => {
                        let text = match &message.content[0] {
                            ContentBlock::Text(text) => text,
                            other => unreachable!("expected text content block, got {other:?}"),
                        };
                        final_text = text.text.clone();
                        break;
                    }
                    _ => {}
                }
            }

            assert_eq!(deltas, vec!["Hello", ", ", "world", "!"]);
            assert_eq!(final_text, "Hello, world!");
        });
    }

    #[test]
    fn extension_stream_simple_js_error_propagates() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async move {
            let (_dir, manager) = load_extension(STREAM_SIMPLE_ERROR, false).await;
            let entries = manager.extension_model_entries();
            let entry = entries
                .iter()
                .find(|e| e.model.provider == "error-provider")
                .expect("error-provider entry");

            let provider = create_provider(entry, Some(&manager)).expect("create provider");
            let ctx = basic_context();
            let opts = basic_options();
            let mut stream = provider.stream(&ctx, &opts).await.expect("stream");

            let mut saw_start = false;
            let mut saw_error = false;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(StreamEvent::Start { .. }) => {
                        saw_start = true;
                    }
                    Err(err) => {
                        // JS error should propagate as an extension error.
                        let msg = err.to_string();
                        assert!(
                            msg.contains("simulated JS error") || msg.contains("error"),
                            "expected JS error message, got: {msg}"
                        );
                        saw_error = true;
                        break;
                    }
                    Ok(StreamEvent::Error { .. }) => {
                        saw_error = true;
                        break;
                    }
                    _ => {}
                }
            }

            assert!(saw_start, "expected a Start event before error");
            assert!(saw_error, "expected JS error to propagate");
        });
    }

    #[test]
    fn extension_stream_simple_unicode_content() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async move {
            let (_dir, manager) = load_extension(STREAM_SIMPLE_UNICODE, false).await;
            let entries = manager.extension_model_entries();
            let entry = entries
                .iter()
                .find(|e| e.model.provider == "unicode-provider")
                .expect("unicode-provider entry");

            let provider = create_provider(entry, Some(&manager)).expect("create provider");
            let ctx = basic_context();
            let opts = basic_options();
            let mut stream = provider.stream(&ctx, &opts).await.expect("stream");

            let mut saw_unicode = false;
            while let Some(item) = stream.next().await {
                let event = item.expect("stream event");
                match event {
                    StreamEvent::Snapshot {
                        update: crate::model::StreamUpdate::TextDelta { delta, .. },
                        ..
                    } => {
                        assert_eq!(delta, "日本語テスト 🦀");
                        saw_unicode = true;
                    }
                    StreamEvent::Done { .. } => break,
                    _ => {}
                }
            }

            assert!(saw_unicode, "expected unicode text delta");
        });
    }

    #[test]
    fn extension_stream_simple_provider_name_and_model() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async move {
            let (_dir, manager) = load_extension(STREAM_SIMPLE_EXTENSION, false).await;
            let entries = manager.extension_model_entries();
            let entry = entries
                .iter()
                .find(|e| e.model.provider == "stream-provider")
                .expect("stream-provider entry");

            let provider = create_provider(entry, Some(&manager)).expect("create provider");
            assert_eq!(provider.name(), "stream-provider");
            assert_eq!(provider.model_id(), "stream-model");
            assert_eq!(provider.api(), "custom-api");
        });
    }

    #[test]
    fn create_provider_returns_extension_provider_for_stream_simple() {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .expect("runtime build");

        runtime.block_on(async move {
            let (_dir, manager) = load_extension(STREAM_SIMPLE_EXTENSION, false).await;
            let entries = manager.extension_model_entries();
            let entry = entries
                .iter()
                .find(|e| e.model.provider == "stream-provider")
                .expect("stream-provider entry");

            // With extensions, should create ExtensionStreamSimpleProvider.
            let provider = create_provider(entry, Some(&manager));
            assert!(provider.is_ok());

            // Without extensions, should fail (unknown provider).
            let provider_no_ext = create_provider(entry, None);
            assert!(provider_no_ext.is_err());
        });
    }

    // ========================================================================
    // bd-g1nx: Provider factory + URL normalization tests
    // ========================================================================

    use crate::models::ModelEntry;
    use crate::provider::{InputType, Model, ModelCost};
    use std::collections::HashMap;

    fn model_entry(provider: &str, api: &str, model_id: &str, base_url: &str) -> ModelEntry {
        ModelEntry {
            model: Model {
                id: model_id.to_string(),
                name: model_id.to_string(),
                api: api.to_string(),
                provider: provider.to_string(),
                base_url: base_url.to_string(),
                reasoning: false,
                input: vec![InputType::Text],
                cost: ModelCost {
                    audio: None,
                    input: 3.0,
                    output: 15.0,
                    cache_read: 0.3,
                    cache_write: 3.75,
                },
                context_window: 200_000,
                max_tokens: 8192,
                headers: HashMap::new(),
            },
            api_key: Some("sk-test-key".to_string()),
            headers: HashMap::new(),
            auth_header: true,
            compat: None,
            oauth_config: None,
        }
    }

    /// gh #221: the factory attaches catalog pricing to priced entries and
    /// leaves unpriced (ad-hoc) entries bare.
    #[test]
    fn create_provider_carries_catalog_pricing_only_when_priced() {
        let priced = model_entry(
            "openai",
            "openai-completions",
            "gpt-4o-mini",
            "https://api.openai.com/v1",
        );
        let provider = create_provider(&priced, None).expect("priced provider");
        assert_eq!(provider.name(), "openai");
        assert_eq!(provider.model_id(), "gpt-4o-mini");
        assert_eq!(provider.api(), "openai-completions");
        assert_eq!(provider.model_cost(), Some(priced.model.cost.clone()));

        let mut unpriced = model_entry(
            "openrouter",
            "openai-completions",
            "deepseek/deepseek-v4-pro",
            "https://openrouter.ai/api/v1",
        );
        unpriced.model.cost = ModelCost {
            audio: None,
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let provider = create_provider(&unpriced, None).expect("unpriced provider");
        assert_eq!(provider.model_cost(), None);
    }

    #[test]
    fn resolve_provider_route_uses_metadata_for_alias_provider() {
        let entry = model_entry(
            "kimi",
            "openai-completions",
            "kimi-k2-instruct",
            "https://api.moonshot.ai/v1",
        );
        let (route, canonical_provider, effective_api) =
            resolve_provider_route(&entry).expect("resolve alias route");
        assert_eq!(route, ProviderRouteKind::ApiOpenAICompletions);
        assert_eq!(canonical_provider, "moonshotai");
        assert_eq!(effective_api, "openai-completions");
    }

    #[test]
    fn resolve_provider_route_openai_unknown_api_defaults_to_native_responses() {
        let entry = model_entry("openai", "openai", "gpt-4o", "https://api.openai.com/v1");
        let (route, canonical_provider, effective_api) =
            resolve_provider_route(&entry).expect("resolve openai route");
        assert_eq!(route, ProviderRouteKind::NativeOpenAIResponses);
        assert_eq!(canonical_provider, "openai");
        assert_eq!(effective_api, "openai");
    }

    #[test]
    fn resolve_provider_route_cloudflare_workers_defaults_to_openai_completions() {
        let entry = model_entry(
            "cloudflare-workers-ai",
            "",
            "@cf/meta/llama-3.1-8b-instruct",
            "https://api.cloudflare.com/client/v4/accounts/test-account/ai/v1",
        );
        let (route, canonical_provider, effective_api) =
            resolve_provider_route(&entry).expect("resolve cloudflare workers route");
        assert_eq!(route, ProviderRouteKind::ApiOpenAICompletions);
        assert_eq!(canonical_provider, "cloudflare-workers-ai");
        assert_eq!(effective_api, "openai-completions");
    }

    #[test]
    fn resolve_provider_route_cloudflare_gateway_defaults_to_openai_completions() {
        let entry = model_entry(
            "cloudflare-ai-gateway",
            "",
            "gpt-4o-mini",
            "https://gateway.ai.cloudflare.com/v1/account-id/gateway-id/openai",
        );
        let (route, canonical_provider, effective_api) =
            resolve_provider_route(&entry).expect("resolve cloudflare gateway route");
        assert_eq!(route, ProviderRouteKind::ApiOpenAICompletions);
        assert_eq!(canonical_provider, "cloudflare-ai-gateway");
        assert_eq!(effective_api, "openai-completions");
    }

    #[test]
    fn resolve_provider_route_uses_native_azure_route_for_cognitive_alias() {
        let entry = model_entry(
            "azure-cognitive-services",
            "openai-completions",
            "gpt-4o-mini",
            "https://myresource.cognitiveservices.azure.com",
        );
        let (route, canonical_provider, effective_api) =
            resolve_provider_route(&entry).expect("resolve azure cognitive route");
        assert_eq!(route, ProviderRouteKind::NativeAzure);
        assert_eq!(canonical_provider, "azure-openai");
        assert_eq!(effective_api, "openai-completions");
    }

    #[test]
    fn resolve_provider_route_uses_native_azure_route_for_legacy_provider_alias() {
        let entry = model_entry(
            "azure-openai-responses",
            "azure-openai-responses",
            "gpt-4o-mini",
            "https://myresource.openai.azure.com",
        );
        let (route, canonical_provider, effective_api) =
            resolve_provider_route(&entry).expect("resolve azure legacy alias route");
        assert_eq!(route, ProviderRouteKind::NativeAzure);
        assert_eq!(canonical_provider, "azure-openai");
        assert_eq!(effective_api, "azure-openai-responses");
    }

    #[test]
    fn resolve_provider_route_accepts_azure_legacy_api_for_custom_provider_id() {
        let entry = model_entry(
            "my-azure",
            "azure-openai-responses",
            "gpt-4o-mini",
            "https://example.invalid",
        );
        let (route, canonical_provider, effective_api) =
            resolve_provider_route(&entry).expect("resolve azure legacy api fallback");
        assert_eq!(route, ProviderRouteKind::NativeAzure);
        assert_eq!(canonical_provider, "my-azure");
        assert_eq!(effective_api, "azure-openai-responses");
    }

    #[test]
    fn resolve_copilot_token_prefers_inline_model_api_key() {
        let mut entry = model_entry("github-copilot", "", "gpt-4o", "");
        entry.api_key = Some("inline-copilot-token".to_string());

        let token = resolve_copilot_token_with_env(&entry, |_| None)
            .expect("inline token should be accepted");
        assert_eq!(token, "inline-copilot-token");
    }

    #[test]
    fn resolve_copilot_token_falls_back_to_env() {
        let mut entry = model_entry("github-copilot", "", "gpt-4o", "");
        entry.api_key = None;

        let token = resolve_copilot_token_with_env(&entry, |name| match name {
            "GITHUB_COPILOT_API_KEY" => Some("env-copilot-token".to_string()),
            _ => None,
        })
        .expect("env token should be accepted");
        assert_eq!(token, "env-copilot-token");
    }

    #[test]
    fn resolve_copilot_token_errors_when_missing_everywhere() {
        let mut entry = model_entry("github-copilot", "", "gpt-4o", "");
        entry.api_key = None;

        let err = resolve_copilot_token_with_env(&entry, |_| None).expect_err("expected error");
        assert!(
            err.to_string().contains("GitHub Copilot requires"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn suggest_similar_providers_finds_prefix_match() {
        let suggestions = suggest_similar_providers("deep");
        assert!(
            suggestions.contains(&"deepinfra".to_string())
                || suggestions.contains(&"deepseek".to_string()),
            "expected deepinfra or deepseek in suggestions: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_similar_providers_finds_substring_match() {
        let suggestions = suggest_similar_providers("flow");
        assert!(
            suggestions.contains(&"siliconflow".to_string()),
            "expected siliconflow in suggestions: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_similar_providers_returns_empty_for_gibberish() {
        let suggestions = suggest_similar_providers("xyzzzabc123");
        assert!(
            suggestions.is_empty(),
            "expected no suggestions for gibberish: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_similar_providers_caps_at_three() {
        let suggestions = suggest_similar_providers("a");
        assert!(
            suggestions.len() <= 3,
            "expected at most 3 suggestions: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_similar_providers_covers_omp_delta_presets() {
        // bd-cv653.7.3: typo/near-miss inputs must keep resolving to the new
        // presets after their aliases joined the table.
        let cases: [(&str, &str); 5] = [
            ("qianfa", "qianfan"),
            ("coreweav", "coreweave"),
            ("opencode-zn", "opencode"),
            ("opencode-g", "opencode-go"),
            ("umans-ai", "umans"),
        ];
        for (input, expected) in cases {
            let suggestions = suggest_similar_providers(input);
            assert!(
                suggestions.contains(&expected.to_string()),
                "expected '{expected}' in suggestions for '{input}': {suggestions:?}"
            );
        }
        // Newly added aliases must not hijack suggestions for unrelated ids.
        let opencode = suggest_similar_providers("opencode");
        assert!(
            opencode.contains(&"opencode".to_string()),
            "exact id must remain the top suggestion: {opencode:?}"
        );
    }

    #[test]
    fn edit_distance_basic_cases() {
        assert_eq!(edit_distance(b"", b""), 0);
        assert_eq!(edit_distance(b"abc", b"abc"), 0);
        assert_eq!(edit_distance(b"abc", b"ab"), 1);
        assert_eq!(edit_distance(b"abc", b"axc"), 1);
        assert_eq!(edit_distance(b"abc", b"abcd"), 1);
        assert_eq!(edit_distance(b"kitten", b"sitting"), 3);
        assert_eq!(edit_distance(b"", b"hello"), 5);
    }

    #[test]
    fn suggest_similar_providers_finds_typo_with_edit_distance() {
        // "anthropick" is edit distance 1 from "anthropic"
        let suggestions = suggest_similar_providers("anthropick");
        assert!(
            suggestions.contains(&"anthropic".to_string()),
            "expected anthropic for typo 'anthropick': {suggestions:?}"
        );
    }

    #[test]
    fn suggest_similar_providers_finds_typo_missing_char() {
        // "openai" with missing letter: "opnai" → edit distance 1
        let suggestions = suggest_similar_providers("opnai");
        assert!(
            suggestions.contains(&"openai".to_string()),
            "expected openai for typo 'opnai': {suggestions:?}"
        );
    }

    #[test]
    fn suggest_similar_providers_finds_transposed_chars() {
        // "gogle" → "google" edit distance 1 (missing 'o')
        let suggestions = suggest_similar_providers("gogle");
        assert!(
            suggestions.contains(&"google".to_string()),
            "expected google for typo 'gogle': {suggestions:?}"
        );
    }

    #[test]
    fn suggest_similar_providers_no_false_positives_for_short_input() {
        // Very short input should not match via edit distance (threshold=0)
        let suggestions = suggest_similar_providers("xy");
        assert!(
            suggestions.is_empty(),
            "expected no suggestions for 'xy': {suggestions:?}"
        );
    }

    #[test]
    fn resolve_azure_provider_runtime_supports_openai_host() {
        let entry = model_entry(
            "azure-openai",
            "openai-completions",
            "gpt-4o",
            "https://myresource.openai.azure.com",
        );
        let runtime =
            resolve_azure_provider_runtime_with_env(&entry, |_| None).expect("resolve runtime");
        assert_eq!(runtime.resource, "myresource");
        assert_eq!(runtime.deployment, "gpt-4o");
        assert_eq!(runtime.api_version, "2024-12-01-preview");
        assert_eq!(
            runtime.endpoint_url,
            "https://myresource.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-12-01-preview"
        );
    }

    #[test]
    fn resolve_azure_provider_runtime_supports_cognitive_services_host() {
        let entry = model_entry(
            "azure-cognitive-services",
            "openai-completions",
            "gpt-4o-mini",
            "https://myresource.cognitiveservices.azure.com/openai/deployments/custom/chat/completions?api-version=2024-10-21",
        );
        let runtime =
            resolve_azure_provider_runtime_with_env(&entry, |_| None).expect("resolve runtime");
        assert_eq!(runtime.resource, "myresource");
        assert_eq!(runtime.deployment, "custom");
        assert_eq!(runtime.api_version, "2024-10-21");
        assert_eq!(
            runtime.endpoint_url,
            "https://myresource.cognitiveservices.azure.com/openai/deployments/custom/chat/completions?api-version=2024-10-21"
        );
    }

    #[test]
    fn resolve_azure_provider_runtime_prefers_base_url_deployment_over_model_id() {
        let entry = model_entry(
            "azure-openai",
            "openai-completions",
            "model-fallback",
            "https://myresource.openai.azure.com/openai/deployments/base-deploy/chat/completions?api-version=2024-10-21",
        );
        let runtime =
            resolve_azure_provider_runtime_with_env(&entry, |_| None).expect("resolve runtime");
        assert_eq!(runtime.resource, "myresource");
        assert_eq!(runtime.deployment, "base-deploy");
        assert_eq!(runtime.api_version, "2024-10-21");
        assert_eq!(
            runtime.endpoint_url,
            "https://myresource.openai.azure.com/openai/deployments/base-deploy/chat/completions?api-version=2024-10-21"
        );
    }

    #[test]
    fn resolve_azure_provider_runtime_env_deployment_overrides_base_url_and_model_id() {
        let entry = model_entry(
            "azure-openai",
            "openai-completions",
            "model-fallback",
            "https://myresource.openai.azure.com/openai/deployments/base-deploy/chat/completions?api-version=2024-10-21",
        );
        let runtime = resolve_azure_provider_runtime_with_env(&entry, |name| match name {
            AZURE_OPENAI_DEPLOYMENT_ENV => Some("env-deploy".to_string()),
            _ => None,
        })
        .expect("resolve runtime");
        assert_eq!(runtime.resource, "myresource");
        assert_eq!(runtime.deployment, "env-deploy");
        assert_eq!(runtime.api_version, "2024-10-21");
        assert_eq!(
            runtime.endpoint_url,
            "https://myresource.openai.azure.com/openai/deployments/env-deploy/chat/completions?api-version=2024-10-21"
        );
    }

    // ── create_provider: built-in provider selection ─────────────────

    #[test]
    fn create_provider_anthropic_by_name() {
        let entry = model_entry(
            "anthropic",
            "anthropic-messages",
            "claude-sonnet-4-5",
            "https://api.anthropic.com",
        );
        let provider = create_provider(&entry, None).expect("anthropic provider");
        assert_eq!(provider.name(), "anthropic");
        assert_eq!(provider.model_id(), "claude-sonnet-4-5");
        assert_eq!(provider.api(), "anthropic-messages");
    }

    #[test]
    fn create_provider_openai_completions_by_name() {
        let entry = model_entry(
            "openai",
            "openai-completions",
            "gpt-4o",
            "https://api.openai.com/v1",
        );
        let provider = create_provider(&entry, None).expect("openai completions provider");
        assert_eq!(provider.name(), "openai");
        assert_eq!(provider.model_id(), "gpt-4o");
    }

    #[test]
    fn create_provider_openai_responses_by_name() {
        let entry = model_entry(
            "openai",
            "openai-responses",
            "gpt-4o",
            "https://api.openai.com/v1",
        );
        let provider = create_provider(&entry, None).expect("openai responses provider");
        assert_eq!(provider.name(), "openai");
        assert_eq!(provider.model_id(), "gpt-4o");
    }

    #[test]
    fn create_provider_openai_defaults_to_responses() {
        // When api is not "openai-completions", OpenAI defaults to Responses API
        let entry = model_entry("openai", "openai", "gpt-4o", "https://api.openai.com/v1");
        let provider = create_provider(&entry, None).expect("openai default responses provider");
        assert_eq!(provider.name(), "openai");
    }

    #[test]
    fn create_provider_google_by_name() {
        let entry = model_entry(
            "google",
            "google-generative-ai",
            "gemini-2.0-flash",
            "https://generativelanguage.googleapis.com",
        );
        let provider = create_provider(&entry, None).expect("google provider");
        assert_eq!(provider.name(), "google");
        assert_eq!(provider.model_id(), "gemini-2.0-flash");
    }

    #[test]
    fn create_provider_cohere_by_name() {
        let entry = model_entry(
            "cohere",
            "cohere-chat",
            "command-r-plus",
            "https://api.cohere.com/v2",
        );
        let provider = create_provider(&entry, None).expect("cohere provider");
        assert_eq!(provider.name(), "cohere");
        assert_eq!(provider.model_id(), "command-r-plus");
    }

    #[test]
    fn create_provider_azure_openai_by_name() {
        let entry = model_entry(
            "azure-openai",
            "openai-completions",
            "gpt-4o",
            "https://myresource.openai.azure.com",
        );
        let provider = create_provider(&entry, None).expect("azure provider");
        assert_eq!(provider.name(), "azure-openai");
        assert_eq!(provider.api(), "azure-openai");
        assert!(!provider.model_id().is_empty());
    }

    #[test]
    fn create_provider_azure_cognitive_services_alias_by_name() {
        let entry = model_entry(
            "azure-cognitive-services",
            "openai-completions",
            "gpt-4o-mini",
            "https://myresource.cognitiveservices.azure.com",
        );
        let provider = create_provider(&entry, None).expect("azure cognitive provider");
        assert_eq!(provider.name(), "azure-cognitive-services");
        assert_eq!(provider.api(), "azure-openai");
        assert!(!provider.model_id().is_empty());
    }

    #[test]
    fn create_provider_cloudflare_workers_ai_by_name() {
        let entry = model_entry(
            "cloudflare-workers-ai",
            "",
            "@cf/meta/llama-3.1-8b-instruct",
            "https://api.cloudflare.com/client/v4/accounts/test-account/ai/v1",
        );
        let provider = create_provider(&entry, None).expect("cloudflare workers provider");
        assert_eq!(provider.name(), "cloudflare-workers-ai");
        assert_eq!(provider.api(), "openai-completions");
        assert_eq!(provider.model_id(), "@cf/meta/llama-3.1-8b-instruct");
    }

    #[test]
    fn create_provider_cloudflare_ai_gateway_by_name() {
        let entry = model_entry(
            "cloudflare-ai-gateway",
            "",
            "gpt-4o-mini",
            "https://gateway.ai.cloudflare.com/v1/account-id/gateway-id/openai",
        );
        let provider = create_provider(&entry, None).expect("cloudflare gateway provider");
        assert_eq!(provider.name(), "cloudflare-ai-gateway");
        assert_eq!(provider.api(), "openai-completions");
        assert_eq!(provider.model_id(), "gpt-4o-mini");
    }

    // ── create_provider: API fallback path ──────────────────────────

    #[test]
    fn create_provider_falls_back_to_api_anthropic_messages() {
        let entry = model_entry(
            "custom-anthropic",
            "anthropic-messages",
            "my-model",
            "https://custom.api.com",
        );
        let provider = create_provider(&entry, None).expect("fallback anthropic provider");
        // Anthropic fallback uses the standard anthropic provider
        assert_eq!(provider.model_id(), "my-model");
    }

    #[test]
    fn create_provider_falls_back_to_api_openai_completions() {
        let entry = model_entry(
            "my-openai-compat",
            "openai-completions",
            "local-model",
            "http://localhost:8080/v1",
        );
        let provider = create_provider(&entry, None).expect("fallback openai completions");
        assert_eq!(provider.model_id(), "local-model");
    }

    #[test]
    fn create_provider_falls_back_to_api_openai_responses() {
        let entry = model_entry(
            "my-openai-compat",
            "openai-responses",
            "local-model",
            "http://localhost:8080/v1",
        );
        let provider = create_provider(&entry, None).expect("fallback openai responses");
        assert_eq!(provider.model_id(), "local-model");
    }

    #[test]
    fn create_provider_falls_back_to_api_cohere_chat() {
        let entry = model_entry(
            "custom-cohere",
            "cohere-chat",
            "custom-r",
            "https://custom-cohere.api.com/v2",
        );
        let provider = create_provider(&entry, None).expect("fallback cohere provider");
        assert_eq!(provider.model_id(), "custom-r");
    }

    #[test]
    fn create_provider_falls_back_to_api_google() {
        let entry = model_entry(
            "custom-google",
            "google-generative-ai",
            "custom-gemini",
            "https://custom.google.com",
        );
        let provider = create_provider(&entry, None).expect("fallback google provider");
        assert_eq!(provider.model_id(), "custom-gemini");
    }

    #[test]
    fn resolve_provider_route_copilot_routes_correctly() {
        let entry = model_entry("github-copilot", "", "gpt-4o", "");
        let (route, canonical, _api) = resolve_provider_route(&entry).expect("copilot route");
        assert_eq!(route, ProviderRouteKind::NativeCopilot);
        assert_eq!(canonical, "github-copilot");
    }

    #[test]
    fn resolve_provider_route_copilot_alias_routes_correctly() {
        let entry = model_entry("copilot", "", "gpt-4o", "");
        let (route, canonical, _api) = resolve_provider_route(&entry).expect("copilot alias route");
        assert_eq!(route, ProviderRouteKind::NativeCopilot);
        assert_eq!(canonical, "github-copilot");
    }

    #[test]
    fn create_provider_unknown_provider_and_api_returns_error() {
        let entry = model_entry(
            "totally-unknown",
            "unknown-api",
            "some-model",
            "https://example.com",
        );
        let Err(err) = create_provider(&entry, None) else {
            panic!();
        };
        let msg = err.to_string();
        assert!(
            msg.contains("not implemented"),
            "expected 'not implemented' message, got: {msg}"
        );
    }

    // ── normalize_anthropic_base ───────────────────────────────────

    #[test]
    fn normalize_anthropic_base_appends_v1_messages() {
        assert_eq!(
            normalize_anthropic_base("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn normalize_anthropic_base_keeps_existing_v1_messages() {
        assert_eq!(
            normalize_anthropic_base("https://api.anthropic.com/v1/messages"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn normalize_anthropic_base_strips_trailing_slash() {
        assert_eq!(
            normalize_anthropic_base("https://api.anthropic.com/"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn normalize_anthropic_base_empty_uses_default() {
        assert_eq!(
            normalize_anthropic_base("   "),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn normalize_anthropic_base_preserves_query_and_fragment() {
        assert_eq!(
            normalize_anthropic_base("https://api.anthropic.com/?via=proxy#frag"),
            "https://api.anthropic.com/v1/messages?via=proxy#frag"
        );
    }

    #[test]
    fn normalize_anthropic_base_handles_opaque_url_fallback() {
        assert_eq!(
            normalize_anthropic_base("data:text/plain,hello"),
            "data:text/plain,hello/v1/messages"
        );
    }

    // ── normalize_openai_base ───────────────────────────────────────

    #[test]
    fn normalize_openai_base_appends_chat_completions_to_v1() {
        assert_eq!(
            normalize_openai_base("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn normalize_openai_base_keeps_existing_chat_completions() {
        assert_eq!(
            normalize_openai_base("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn normalize_openai_base_strips_trailing_slash() {
        assert_eq!(
            normalize_openai_base("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn normalize_openai_base_strips_responses_suffix() {
        assert_eq!(
            normalize_openai_base("https://api.openai.com/v1/responses"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn normalize_openai_base_official_bare_url_gets_v1_chat_completions() {
        assert_eq!(
            normalize_openai_base("https://api.openai.com"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn normalize_openai_base_official_default_port_gets_v1_chat_completions() {
        assert_eq!(
            normalize_openai_base("https://api.openai.com:443"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn normalize_openai_base_strips_non_v1_official_responses_suffix() {
        assert_eq!(
            normalize_openai_base("https://api.openai.com/responses"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn normalize_openai_base_custom_bare_url_gets_chat_completions() {
        assert_eq!(
            normalize_openai_base("https://my-llm-proxy.com"),
            "https://my-llm-proxy.com/chat/completions"
        );
    }

    #[test]
    fn normalize_openai_base_preserves_query_and_fragment_on_official_origin() {
        assert_eq!(
            normalize_openai_base("https://api.openai.com:443/?via=proxy#frag"),
            "https://api.openai.com/v1/chat/completions?via=proxy#frag"
        );
    }

    #[test]
    fn normalize_openai_base_empty_uses_default() {
        assert_eq!(
            normalize_openai_base(""),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn normalize_openai_base_handles_opaque_url_fallback() {
        assert_eq!(
            normalize_openai_base("data:text/plain,hello"),
            "data:text/plain,hello/chat/completions"
        );
    }

    // ── normalize_openai_responses_base ─────────────────────────────

    #[test]
    fn normalize_responses_appends_responses_to_v1() {
        assert_eq!(
            normalize_openai_responses_base("https://api.openai.com/v1"),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn normalize_responses_keeps_existing_responses() {
        assert_eq!(
            normalize_openai_responses_base("https://api.openai.com/v1/responses"),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn normalize_responses_strips_trailing_slash() {
        assert_eq!(
            normalize_openai_responses_base("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn normalize_responses_strips_chat_completions_suffix() {
        assert_eq!(
            normalize_openai_responses_base("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn normalize_responses_official_bare_url_gets_v1_responses() {
        assert_eq!(
            normalize_openai_responses_base("https://api.openai.com"),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn normalize_responses_official_default_port_gets_v1_responses() {
        assert_eq!(
            normalize_openai_responses_base("https://api.openai.com:443"),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn normalize_responses_strips_non_v1_official_chat_completions_suffix() {
        assert_eq!(
            normalize_openai_responses_base("https://api.openai.com/chat/completions"),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn normalize_responses_custom_bare_url_gets_responses() {
        assert_eq!(
            normalize_openai_responses_base("https://my-llm-proxy.com"),
            "https://my-llm-proxy.com/responses"
        );
    }

    #[test]
    fn normalize_responses_preserves_query_and_fragment() {
        assert_eq!(
            normalize_openai_responses_base("https://my-llm-proxy.com/api?via=proxy#frag"),
            "https://my-llm-proxy.com/api/responses?via=proxy#frag"
        );
    }

    #[test]
    fn normalize_responses_preserves_query_and_fragment_on_official_origin() {
        assert_eq!(
            normalize_openai_responses_base("https://api.openai.com:443/?via=proxy#frag"),
            "https://api.openai.com/v1/responses?via=proxy#frag"
        );
    }

    #[test]
    fn normalize_responses_base_empty_uses_default() {
        assert_eq!(
            normalize_openai_responses_base("  "),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn normalize_responses_base_handles_opaque_url_fallback() {
        assert_eq!(
            normalize_openai_responses_base("data:text/plain,hello"),
            "data:text/plain,hello/responses"
        );
    }

    // ── normalize_openai_codex_responses_base ──────────────────────

    #[test]
    fn normalize_codex_responses_base_empty_uses_default() {
        assert_eq!(
            normalize_openai_codex_responses_base(""),
            openai_responses::CODEX_RESPONSES_API_URL
        );
    }

    #[test]
    fn normalize_codex_responses_base_keeps_existing_suffix() {
        assert_eq!(
            normalize_openai_codex_responses_base(
                "https://chatgpt.com/backend-api/codex/responses"
            ),
            "https://chatgpt.com/backend-api/codex/responses"
        );
    }

    #[test]
    fn normalize_codex_responses_base_appends_suffix_from_backend_api() {
        assert_eq!(
            normalize_openai_codex_responses_base("https://chatgpt.com/backend-api"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
    }

    #[test]
    fn normalize_codex_responses_base_preserves_query_and_fragment() {
        assert_eq!(
            normalize_openai_codex_responses_base("https://chatgpt.com/backend-api?via=proxy#frag"),
            "https://chatgpt.com/backend-api/codex/responses?via=proxy#frag"
        );
    }

    #[test]
    fn normalize_codex_responses_base_handles_opaque_url_fallback() {
        assert_eq!(
            normalize_openai_codex_responses_base("data:text/plain,hello"),
            "data:text/plain,hello/backend-api/codex/responses"
        );
    }

    // ── normalize_cohere_base ───────────────────────────────────────

    #[test]
    fn normalize_cohere_appends_chat_to_v2() {
        assert_eq!(
            normalize_cohere_base("https://api.cohere.com/v2"),
            "https://api.cohere.com/v2/chat"
        );
    }

    #[test]
    fn normalize_cohere_keeps_existing_chat() {
        assert_eq!(
            normalize_cohere_base("https://api.cohere.com/v2/chat"),
            "https://api.cohere.com/v2/chat"
        );
    }

    #[test]
    fn normalize_cohere_strips_trailing_slash() {
        assert_eq!(
            normalize_cohere_base("https://api.cohere.com/v2/"),
            "https://api.cohere.com/v2/chat"
        );
    }

    #[test]
    fn normalize_cohere_official_bare_url_gets_v2_chat() {
        assert_eq!(
            normalize_cohere_base("https://api.cohere.com"),
            "https://api.cohere.com/v2/chat"
        );
    }

    #[test]
    fn normalize_cohere_official_default_port_gets_v2_chat() {
        assert_eq!(
            normalize_cohere_base("https://api.cohere.com:443"),
            "https://api.cohere.com/v2/chat"
        );
    }

    #[test]
    fn normalize_cohere_custom_bare_url_gets_chat() {
        assert_eq!(
            normalize_cohere_base("https://custom-cohere.example.com"),
            "https://custom-cohere.example.com/chat"
        );
    }

    #[test]
    fn normalize_cohere_preserves_query_and_fragment() {
        assert_eq!(
            normalize_cohere_base("https://custom-cohere.example.com/v2?tenant=test#frag"),
            "https://custom-cohere.example.com/v2/chat?tenant=test#frag"
        );
    }

    #[test]
    fn normalize_cohere_preserves_query_and_fragment_on_official_origin() {
        assert_eq!(
            normalize_cohere_base("https://api.cohere.com:443/?tenant=test#frag"),
            "https://api.cohere.com/v2/chat?tenant=test#frag"
        );
    }

    #[test]
    fn normalize_cohere_base_empty_uses_default() {
        assert_eq!(normalize_cohere_base(""), "https://api.cohere.com/v2/chat");
    }

    #[test]
    fn normalize_cohere_base_handles_opaque_url_fallback() {
        assert_eq!(
            normalize_cohere_base("data:text/plain,hello"),
            "data:text/plain,hello/chat"
        );
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn normalize_anthropic_base_is_idempotent_and_targets_v1_messages(
                base in "[A-Za-z0-9:/._-]{1,96}"
            ) {
                let normalized = normalize_anthropic_base(&base);
                prop_assert!(normalized.ends_with("/v1/messages"));
                prop_assert_eq!(normalize_anthropic_base(&normalized), normalized);
            }

            #[test]
            fn normalize_openai_base_is_idempotent_and_targets_chat_completions(
                base in "[A-Za-z0-9:/._-]{1,96}"
            ) {
                let normalized = normalize_openai_base(&base);
                prop_assert!(normalized.ends_with("/chat/completions"));
                prop_assert_eq!(normalize_openai_base(&normalized), normalized);
            }

            #[test]
            fn normalize_openai_responses_base_is_idempotent_and_targets_responses(
                base in "[A-Za-z0-9:/._-]{1,96}"
            ) {
                let normalized = normalize_openai_responses_base(&base);
                prop_assert!(normalized.ends_with("/responses"));
                prop_assert_eq!(normalize_openai_responses_base(&normalized), normalized);
            }

            #[test]
            fn normalize_cohere_base_is_idempotent_and_targets_chat(
                base in "[A-Za-z0-9:/._-]{1,96}"
            ) {
                let normalized = normalize_cohere_base(&base);
                prop_assert!(normalized.ends_with("/chat"));
                prop_assert_eq!(normalize_cohere_base(&normalized), normalized);
            }

            #[test]
            fn normalize_openai_base_rewrites_responses_suffix(
                host in "[a-z0-9-]{1,32}",
                trailing_slashes in 0usize..4
            ) {
                let base = format!(
                    "https://{host}.example/v1/responses{}",
                    "/".repeat(trailing_slashes)
                );
                prop_assert_eq!(
                    normalize_openai_base(&base),
                    format!("https://{host}.example/v1/chat/completions")
                );
            }

            #[test]
            fn normalize_openai_responses_base_rewrites_chat_completions_suffix(
                host in "[a-z0-9-]{1,32}",
                trailing_slashes in 0usize..4
            ) {
                let base = format!(
                    "https://{host}.example/v1/chat/completions{}",
                    "/".repeat(trailing_slashes)
                );
                prop_assert_eq!(
                    normalize_openai_responses_base(&base),
                    format!("https://{host}.example/v1/responses")
                );
            }
        }
    }

    // ── bd-3uqg.2.4: Compat override propagation ─────────────────────

    use crate::models::CompatConfig;

    fn compat_with_custom_headers() -> CompatConfig {
        let mut custom = HashMap::new();
        custom.insert("X-Custom-Header".to_string(), "test-value".to_string());
        custom.insert("X-Provider-Tag".to_string(), "override".to_string());
        CompatConfig {
            custom_headers: Some(custom),
            ..Default::default()
        }
    }

    fn model_entry_with_compat(
        provider: &str,
        api: &str,
        model_id: &str,
        base_url: &str,
        compat: CompatConfig,
    ) -> ModelEntry {
        let mut entry = model_entry(provider, api, model_id, base_url);
        entry.compat = Some(compat);
        entry
    }

    #[test]
    fn create_provider_anthropic_accepts_compat_config() {
        let entry = model_entry_with_compat(
            "anthropic",
            "anthropic-messages",
            "claude-sonnet-4-5",
            "https://api.anthropic.com",
            compat_with_custom_headers(),
        );
        let provider = create_provider(&entry, None).expect("anthropic with compat");
        assert_eq!(provider.name(), "anthropic");
    }

    #[test]
    fn create_provider_openai_completions_accepts_compat_config() {
        let entry = model_entry_with_compat(
            "openai",
            "openai-completions",
            "gpt-4o",
            "https://api.openai.com/v1",
            CompatConfig {
                max_tokens_field: Some("max_completion_tokens".to_string()),
                system_role_name: Some("developer".to_string()),
                supports_tools: Some(false),
                ..Default::default()
            },
        );
        let provider = create_provider(&entry, None).expect("openai completions with compat");
        assert_eq!(provider.name(), "openai");
    }

    #[test]
    fn create_provider_openai_responses_accepts_compat_config() {
        let entry = model_entry_with_compat(
            "openai",
            "openai-responses",
            "gpt-4o",
            "https://api.openai.com/v1",
            compat_with_custom_headers(),
        );
        let provider = create_provider(&entry, None).expect("openai responses with compat");
        assert_eq!(provider.name(), "openai");
    }

    #[test]
    fn create_provider_cohere_accepts_compat_config() {
        let entry = model_entry_with_compat(
            "cohere",
            "cohere-chat",
            "command-r-plus",
            "https://api.cohere.com/v2",
            compat_with_custom_headers(),
        );
        let provider = create_provider(&entry, None).expect("cohere with compat");
        assert_eq!(provider.name(), "cohere");
    }

    #[test]
    fn create_provider_google_accepts_compat_config() {
        let entry = model_entry_with_compat(
            "google",
            "google-generative-ai",
            "gemini-2.0-flash",
            "https://generativelanguage.googleapis.com",
            compat_with_custom_headers(),
        );
        let provider = create_provider(&entry, None).expect("google with compat");
        assert_eq!(provider.name(), "google");
    }

    #[test]
    fn create_provider_fallback_api_routes_accept_compat_config() {
        // Custom provider using anthropic-messages API fallback
        let entry = model_entry_with_compat(
            "custom-anthropic",
            "anthropic-messages",
            "my-model",
            "https://custom.api.com",
            compat_with_custom_headers(),
        );
        let provider = create_provider(&entry, None).expect("fallback anthropic with compat");
        assert_eq!(provider.model_id(), "my-model");

        // Custom provider using openai-completions API fallback
        let entry = model_entry_with_compat(
            "my-groq-clone",
            "openai-completions",
            "llama-3.1",
            "http://localhost:8080/v1",
            compat_with_custom_headers(),
        );
        let provider = create_provider(&entry, None).expect("fallback openai with compat");
        assert_eq!(provider.model_id(), "llama-3.1");

        // Custom provider using cohere-chat API fallback
        let entry = model_entry_with_compat(
            "custom-cohere",
            "cohere-chat",
            "custom-r",
            "https://custom-cohere.api.com/v2",
            compat_with_custom_headers(),
        );
        let provider = create_provider(&entry, None).expect("fallback cohere with compat");
        assert_eq!(provider.model_id(), "custom-r");

        // Custom provider using google-generative-ai API fallback
        let entry = model_entry_with_compat(
            "custom-google",
            "google-generative-ai",
            "custom-gemini",
            "https://custom.google.com",
            compat_with_custom_headers(),
        );
        let provider = create_provider(&entry, None).expect("fallback google with compat");
        assert_eq!(provider.model_id(), "custom-gemini");
    }

    // ── bd-3uqg.3.1: Google Vertex AI provider routing ──────────────

    #[test]
    fn resolve_provider_route_google_vertex_routes_to_native() {
        let entry = model_entry(
            "google-vertex",
            "google-vertex",
            "gemini-2.0-flash",
            "https://us-central1-aiplatform.googleapis.com/v1/projects/my-project/locations/us-central1/publishers/google/models/gemini-2.0-flash",
        );
        let (route, canonical_provider, effective_api) =
            resolve_provider_route(&entry).expect("resolve google-vertex route");
        assert_eq!(route, ProviderRouteKind::NativeGoogleVertex);
        assert_eq!(canonical_provider, "google-vertex");
        assert_eq!(effective_api, "google-vertex");
    }

    #[test]
    fn resolve_provider_route_vertexai_alias_routes_to_native() {
        let entry = model_entry(
            "vertexai",
            "google-vertex",
            "gemini-2.0-flash",
            "https://us-central1-aiplatform.googleapis.com/v1/projects/my-project/locations/us-central1/publishers/google/models/gemini-2.0-flash",
        );
        let (route, canonical_provider, effective_api) =
            resolve_provider_route(&entry).expect("resolve vertexai alias route");
        assert_eq!(route, ProviderRouteKind::NativeGoogleVertex);
        assert_eq!(canonical_provider, "google-vertex");
        assert_eq!(effective_api, "google-vertex");
    }

    #[test]
    fn resolve_provider_route_google_vertex_api_fallback() {
        // Unknown provider but google-vertex API should still route correctly
        let entry = model_entry(
            "custom-vertex",
            "google-vertex",
            "gemini-2.0-flash",
            "https://us-central1-aiplatform.googleapis.com/v1/projects/my-project/locations/us-central1/publishers/google/models/gemini-2.0-flash",
        );
        let (route, _canonical_provider, effective_api) =
            resolve_provider_route(&entry).expect("resolve google-vertex fallback");
        assert_eq!(route, ProviderRouteKind::NativeGoogleVertex);
        assert_eq!(effective_api, "google-vertex");
    }

    #[test]
    fn create_provider_google_vertex_from_full_url() {
        let entry = model_entry(
            "google-vertex",
            "google-vertex",
            "gemini-2.0-flash",
            "https://us-central1-aiplatform.googleapis.com/v1/projects/my-project/locations/us-central1/publishers/google/models/gemini-2.0-flash",
        );
        let provider = create_provider(&entry, None).expect("google-vertex from full URL");
        assert_eq!(provider.name(), "google-vertex");
        assert_eq!(provider.api(), "google-vertex");
        assert_eq!(provider.model_id(), "gemini-2.0-flash");
    }

    #[test]
    fn create_provider_google_vertex_anthropic_publisher() {
        let entry = model_entry(
            "google-vertex",
            "google-vertex",
            "claude-sonnet-4-5",
            "https://us-east5-aiplatform.googleapis.com/v1/projects/my-project/locations/us-east5/publishers/anthropic/models/claude-sonnet-4-5",
        );
        let provider =
            create_provider(&entry, None).expect("google-vertex with anthropic publisher");
        assert_eq!(provider.name(), "google-vertex");
        assert_eq!(provider.model_id(), "claude-sonnet-4-5");
    }

    #[test]
    fn create_provider_google_vertex_accepts_compat_config() {
        let entry = model_entry_with_compat(
            "google-vertex",
            "google-vertex",
            "gemini-2.0-flash",
            "https://us-central1-aiplatform.googleapis.com/v1/projects/my-project/locations/us-central1/publishers/google/models/gemini-2.0-flash",
            compat_with_custom_headers(),
        );
        let provider = create_provider(&entry, None).expect("google-vertex with compat");
        assert_eq!(provider.name(), "google-vertex");
    }

    #[test]
    fn create_provider_compat_none_accepted_by_all_routes() {
        // Verify None compat doesn't break anything (regression guard)
        let routes = [
            (
                "anthropic",
                "anthropic-messages",
                "https://api.anthropic.com",
            ),
            ("openai", "openai-completions", "https://api.openai.com/v1"),
            ("openai", "openai-responses", "https://api.openai.com/v1"),
            ("cohere", "cohere-chat", "https://api.cohere.com/v2"),
            (
                "google",
                "google-generative-ai",
                "https://generativelanguage.googleapis.com",
            ),
            (
                "google-vertex",
                "google-vertex",
                "https://us-central1-aiplatform.googleapis.com/v1/projects/my-project/locations/us-central1/publishers/google/models/test-model",
            ),
        ];
        for (provider, api, base_url) in routes {
            let entry = model_entry(provider, api, "test-model", base_url);
            assert!(
                entry.compat.is_none(),
                "expected None compat for {provider}"
            );
            let result = create_provider(&entry, None);
            assert!(
                result.is_ok(),
                "create_provider failed for {provider} with None compat: {:?}",
                result.err()
            );
        }
    }

    #[test]
    fn provider_capabilities_for_id_matches_all_native_provider_traits() {
        let providers: Vec<Box<dyn Provider>> = vec![
            Box::new(anthropic::AnthropicProvider::new("claude-sonnet-4-5")),
            Box::new(openai::OpenAIProvider::new("gpt-4o")),
            Box::new(openai_responses::OpenAIResponsesProvider::new("gpt-4o")),
            Box::new(gemini::GeminiProvider::new("gemini-2.5-pro")),
            Box::new(cohere::CohereProvider::new("command-r-plus")),
            Box::new(azure::AzureOpenAIProvider::new("res", "dep")),
            Box::new(bedrock::BedrockProvider::new(
                "anthropic.claude-3-5-sonnet-20241022-v2:0",
            )),
            Box::new(vertex::VertexProvider::new("gemini-2.0-flash")),
            Box::new(copilot::CopilotProvider::new("gpt-4o", "ghu_test_token")),
            Box::new(gitlab::GitLabProvider::new("duo-chat")),
            Box::new(cursor::CursorProvider::new("cursor-fast")),
        ];
        for provider in &providers {
            assert_eq!(
                provider.capabilities(),
                provider_capabilities_for_id(provider.name()),
                "static capabilities drifted from Provider::capabilities() for {}",
                provider.name()
            );
        }
        assert_eq!(
            provider_capabilities_for_id("gitlab-duo").summary(),
            "multi_turn, tool_use"
        );
        assert_eq!(
            provider_capabilities_for_id("cursor-agent").summary(),
            "multi_turn, tool_use, streaming"
        );
        assert_eq!(
            provider_capabilities_for_id("anthropic").summary(),
            "multi_turn, tool_use, streaming, vision"
        );
    }
}
