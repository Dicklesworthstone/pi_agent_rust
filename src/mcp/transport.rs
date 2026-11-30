//! MCP transports (bd-cv653.6.1).
//!
//! Stdio uses MCP's newline-delimited JSON-RPC wire format with a strict env
//! allowlist; streamable HTTP does POST-per-message with JSON or SSE responses,
//! `Mcp-Session-Id` continuity, and custom headers. Legacy SSE discovers a
//! separate POST endpoint and routes responses over one persistent GET stream.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver as StdReceiver, SyncSender as StdSyncSender, TrySendError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::{FutureExt as _, StreamExt as _};
use serde_json::Value;

use super::progress::ProgressRegistry;
use super::tasks::TaskCapabilities;
use crate::error::{Error, Result};
use crate::lsp::jsonrpc::{
    CompletionWaitError, MCP_ENV_ALLOWLIST, PublicTailBuffer, RpcErrorObject, await_completion,
};
use crate::tools::{ProcessCleanupMode, ProcessGuard};

#[cfg(test)]
mod progress_tests;

#[cfg(any(unix, windows))]
pub(crate) mod cancellable_stdio;

#[path = "sse_transport.rs"]
mod legacy_sse;
pub use legacy_sse::SseTransport;

/// Default per-request timeout for MCP calls.
pub const DEFAULT_MCP_TIMEOUT: Duration = Duration::from_secs(30);
/// Cap on an HTTP response body (10 MiB).
const MAX_HTTP_BODY: usize = 10 * 1024 * 1024;
/// Bound teardown calls so an unresponsive server cannot stall shutdown.
const HTTP_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Cancellation is best-effort, but must never become an unbounded drop task.
const HTTP_CANCEL_TIMEOUT: Duration = Duration::from_secs(2);
/// Per-logical-stream event-id budget. Exhaustion fails closed rather than
/// forgetting old ids and risking duplicate server-request side effects.
const MAX_HTTP_SSE_EVENT_IDS: usize = 4096;
/// Avoid tight polling when a server omits its retry hint or supplies zero.
const HTTP_SSE_DEFAULT_RETRY: Duration = Duration::from_secs(1);
const HTTP_SSE_MIN_RETRY: Duration = Duration::from_millis(100);
/// Slice untrusted retry values to avoid overflowing the runtime's timer.
const HTTP_SSE_RETRY_SLICE: Duration = Duration::from_secs(60);
/// Preferred MCP protocol revision, matching OMP's current handshake.
pub const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
/// Revisions whose shared handshake, tools, resources, and prompts we support.
const SUPPORTED_MCP_PROTOCOL_VERSIONS: &[&str] = &[
    MCP_PROTOCOL_VERSION,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

fn tool_err(code: &str, message: impl Into<String>) -> Error {
    Error::tool("mcp", format!("[{code}] {}", message.into()))
}

/// Validate the server's negotiated revision before publishing any transport.
/// HTTP also uses this before accepting a session ID from the response headers.
pub(super) fn validate_initialize_result(result: &Value) -> Result<&str> {
    let result = result
        .as_object()
        .ok_or_else(|| tool_err("MCP_PROTOCOL", "initialize result must be an object"))?;
    let version = result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 64)
        .ok_or_else(|| {
            tool_err(
                "MCP_PROTOCOL",
                "initialize result has an invalid protocolVersion",
            )
        })?;
    if !SUPPORTED_MCP_PROTOCOL_VERSIONS.contains(&version) {
        return Err(tool_err(
            "MCP_PROTOCOL",
            format!(
                "server selected unsupported protocolVersion {version:?}; supported versions are {}",
                SUPPORTED_MCP_PROTOCOL_VERSIONS.join(", ")
            ),
        ));
    }
    if !result.get("capabilities").is_some_and(Value::is_object) {
        return Err(tool_err(
            "MCP_PROTOCOL",
            "initialize result requires an object-valued capabilities field",
        ));
    }
    let server_info = result
        .get("serverInfo")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            tool_err(
                "MCP_PROTOCOL",
                "initialize result requires an object-valued serverInfo field",
            )
        })?;
    if server_info.get("name").and_then(Value::as_str).is_none()
        || server_info.get("version").and_then(Value::as_str).is_none()
    {
        return Err(tool_err(
            "MCP_PROTOCOL",
            "initialize result serverInfo requires string name and version fields",
        ));
    }
    Ok(version)
}

/// One immutable, client-selected workspace. Server requests never select or
/// expand this scope, and changing a server's process cwd cannot change it.
#[derive(Default)]
struct ClientRoots {
    roots: OnceLock<Value>,
    elicitation: std::sync::Arc<super::elicitation::ElicitationRegistry>,
    updates: OnceLock<super::updates::ContextUpdateConnection>,
    updates_binding: Mutex<()>,
}

impl ClientRoots {
    fn configure_context_updates(
        &self,
        inbox: std::sync::Arc<super::updates::ContextUpdates>,
    ) -> Result<()> {
        let _binding = lock(&self.updates_binding);
        if let Some(connection) = self.updates.get() {
            return if connection.belongs_to(&inbox) {
                Ok(())
            } else {
                Err(tool_err(
                    "MCP_PROTOCOL",
                    "a context inbox cannot change within a connection",
                ))
            };
        }
        self.updates.set(inbox.connect()?).map_err(|_| {
            tool_err(
                "MCP_PROTOCOL",
                "a context inbox was already bound to this connection",
            )
        })
    }

    fn configure(&self, workspace: &Path) -> Result<()> {
        let path = workspace.canonicalize().map_err(|error| {
            tool_err(
                "MCP_ROOT_INVALID",
                format!("cannot resolve workspace root: {error}"),
            )
        })?;
        if !path.is_dir() {
            return Err(tool_err(
                "MCP_ROOT_INVALID",
                "workspace root must be a directory",
            ));
        }
        let uri = url::Url::from_file_path(&path)
            .map_err(|()| tool_err("MCP_ROOT_INVALID", "workspace has no absolute file URI"))?;
        let mut root = serde_json::json!({"uri": uri.as_str()});
        if let Some(name) = path.file_name().and_then(|name| name.to_str())
            && !name.chars().any(char::is_control)
        {
            root["name"] = Value::String(name.to_string());
        }
        let roots = serde_json::json!({"roots": [root]});
        match self.roots.set(roots) {
            Ok(()) => Ok(()),
            Err(roots) if self.roots.get() == Some(&roots) => Ok(()),
            Err(_) => Err(tool_err(
                "MCP_ROOT_INVALID",
                "an MCP connection's workspace root cannot change",
            )),
        }
    }

    fn capabilities(&self) -> Value {
        if self.roots.get().is_some() {
            serde_json::json!({"roots": {"listChanged": false}, "tasks": {}, "elicitation": {"form": {}, "url": {}}, "sampling": {}})
        } else {
            serde_json::json!({"tasks": {}, "elicitation": {"form": {}, "url": {}}, "sampling": {}})
        }
    }

    fn response(&self, method: &str, id: &Value) -> Value {
        let result = match method {
            "ping" => Some(serde_json::json!({})),
            "roots/list" => self.roots.get().cloned(),
            _ => None,
        };
        result.map_or_else(
            || {
                serde_json::json!({
                    "jsonrpc": "2.0", "id": id,
                    "error": {"code": -32601, "message": "client method is not supported"}
                })
            },
            |result| serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}),
        )
    }

    fn route(
        &self,
        method: &str,
        id: &Value,
        params: Option<&Value>,
        generation: u64,
    ) -> Option<Value> {
        if method == "elicitation/create" {
            self.elicitation.route(id, params, generation)
        } else if method == "sampling/createMessage" {
            self.elicitation.route_sampling(id, params, generation)
        } else {
            Some(self.response(method, id))
        }
    }
}

/// One transport connection to an MCP server.
#[async_trait]
pub trait McpTransport: Send + Sync {
    /// Select the session workspace before initialization. Custom transports
    /// may leave roots unsupported; the default advertises no capabilities.
    ///
    /// # Errors
    /// Built-in transports reject inaccessible roots and changes of scope.
    fn configure_workspace_root(&self, _workspace: &Path) -> Result<()> {
        Ok(())
    }
    /// Bind the manager's bounded, server-specific context update inbox before
    /// initialization. Custom transports may leave subscriptions unsupported.
    ///
    /// # Errors
    /// Native transports reject changing an already bound inbox.
    fn configure_context_updates(
        &self,
        _inbox: std::sync::Arc<super::updates::ContextUpdates>,
    ) -> Result<()> {
        Ok(())
    }
    /// Connection-specific access to resource subscriptions and change notices.
    fn context_update_connection(&self) -> Option<&super::updates::ContextUpdateConnection> {
        None
    }
    /// Preferred revision for this transport's initialization handshake.
    fn preferred_protocol_version(&self) -> &'static str {
        MCP_PROTOCOL_VERSION
    }
    /// Capabilities actually implemented by this configured transport.
    fn client_capabilities(&self) -> Value {
        serde_json::json!({})
    }
    /// Task operations admitted by this exact negotiated connection. Custom
    /// transports opt in explicitly; advertising a revision alone is not enough.
    fn task_capabilities(&self) -> TaskCapabilities {
        TaskCapabilities::default()
    }
    /// Retain the validated initialize result before the manager publishes the
    /// connection. HTTP retains it atomically with its logical session instead.
    fn record_initialize_result(&self, result: &Value) -> Result<()> {
        validate_initialize_result(result).map(|_| ())
    }
    /// Best-effort cancellation of an already-created task in the captured
    /// generation. This never reconnects, replays a tool, or grants authority.
    /// Implementations may only enqueue bounded cleanup; acknowledgement and
    /// rollback of remote effects are not implied by this call.
    fn cancel_task(&self, _task_id: &str, _generation: u64) {}
    /// Connection-owned form/sampling mailbox. User interaction runs only on a
    /// registered tool caller; custom transports opt in explicitly.
    fn elicitation_registry(
        &self,
    ) -> Option<&std::sync::Arc<super::elicitation::ElicitationRegistry>> {
        None
    }
    /// Reply to a server request without taking the outbound request lane:
    /// that lane may be held by the tool awaiting this very response.
    /// Implementations must never renew or change the admitted generation.
    async fn respond_to_server_request(&self, _response: Value, _generation: u64) -> Result<()> {
        Err(tool_err(
            "MCP_PROTOCOL",
            "server request responses are unsupported",
        ))
    }
    /// Optional, connection-owned progress router. Existing custom transports
    /// remain valid without an observer and receive no progress token.
    fn progress_registry(&self) -> Option<&std::sync::Arc<ProgressRegistry>> {
        None
    }
    /// Logical protocol-session generation used to isolate progress across
    /// in-place HTTP session renewal. A stdio connection has one generation.
    fn progress_generation(&self) -> u64 {
        0
    }
    /// Consume a server tools/list invalidation for this transport generation.
    /// Custom transports that do not receive server notifications remain false.
    fn take_tools_list_changed(&self) -> bool {
        false
    }
    /// Send a request and await its response.
    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value>;
    /// Send with a manager-owned dispatch lease. A transport that queues work
    /// may claim the lease immediately before its first write. The default
    /// conservatively claims before entering `request`, preserving uncertain
    /// delivery handling for transports without finer dispatch information.
    async fn request_with_dispatch(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        dispatch: std::sync::Arc<RequestDispatch>,
    ) -> Result<Value> {
        if !dispatch.claim() {
            return Err(tool_err("MCP_CANCELLED", "request revoked before dispatch"));
        }
        self.request(method, params, timeout).await
    }
    /// Dispatch only in the logical session that admitted the tool catalog or
    /// task identity. This also protects ordinary tools/call: a newer catalog
    /// may change its input schema or require task augmentation. Native HTTP
    /// checks under its request lane and never renews or replays this request.
    async fn request_in_task_generation(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        dispatch: std::sync::Arc<RequestDispatch>,
        generation: u64,
    ) -> Result<Value> {
        if self.progress_generation() != generation {
            return Err(task_session_changed_before_dispatch());
        }
        self.request_with_dispatch(method, params, timeout, dispatch)
            .await
    }
    /// Send a notification.
    async fn notify(&self, method: &str, params: Value) -> Result<()>;
    /// Whether the transport is still usable.
    fn is_alive(&self) -> bool;
    /// Whether a native authentication failure retired this generation.
    /// Background HTTP receive failures retain this cause for the manager.
    fn authentication_required(&self) -> bool {
        false
    }
    /// Synchronously abort in-flight work. This is the cancellation-safe
    /// teardown path used when a connection future is dropped at a deadline.
    fn abort(&self);
    /// Retire only the logical session that owned an abandoned call. Native
    /// HTTP makes the generation comparison and terminal admission atomic, so
    /// an obsolete owner cannot retire a replacement negotiated in place.
    fn abort_in_generation(&self, generation: u64) -> bool {
        if self.progress_generation() != generation {
            return false;
        }
        self.abort();
        true
    }
    /// Activate transport-owned background work after the MCP handshake.
    /// Stdio has no separate receive channel; Streamable HTTP uses this for
    /// its optional server-message GET stream. Legacy SSE starts its required
    /// reader during the first request, because initialization replies use it.
    async fn activate(self: std::sync::Arc<Self>) -> Result<()> {
        Ok(())
    }
    /// Close the transport (best effort).
    async fn close(&self);
    /// Recent server stderr (stdio) or last HTTP error detail, for `/mcp`.
    fn diagnostics_tail(&self) -> String;
}

// ============================================================================
// stdio transport
// ============================================================================

/// Maximum encoded size of one MCP stdio JSON-RPC message (10 MiB).
const MAX_STDIO_MESSAGE_BYTES: usize = 10 * 1024 * 1024;
/// A small bounded queue keeps pipe writes off async workers without allowing
/// an unresponsive server to accumulate unbounded outbound messages.
const STDIO_WRITER_QUEUE_CAP: usize = 8;
/// Grace periods for orderly stdin close and TERM before the final tree kill.
const STDIO_CLOSE_GRACE: Duration = Duration::from_millis(100);
const STDIO_TERM_GRACE: Duration = Duration::from_millis(100);
/// Give a responsive server one scheduling turn to observe a cancellation
/// notification before the timed-out connection is torn down.
const STDIO_CANCEL_GRACE: Duration = Duration::from_millis(20);

type StdioOutcome = std::result::Result<Value, McpStdioError>;
type StdioPending = Mutex<HashMap<u64, StdSyncSender<StdioOutcome>>>;

/// A single request's permission to reach the server.
///
/// Queue admission is not dispatch: the writer and manager race for this lease
/// before the first pipe write, so abandoned queued work cannot gain remote
/// effects afterward.
///
/// Transports overriding [`McpTransport::request_with_dispatch`] must claim
/// this lease before sending any request bytes and send nothing if it fails.
pub struct RequestDispatch(AtomicU8);

impl RequestDispatch {
    const QUEUED: u8 = 0;
    const CLAIMED: u8 = 1;
    const REVOKED: u8 = 2;
    const ABANDONED: u8 = 3;

    pub(crate) const fn new() -> Self {
        Self(AtomicU8::new(Self::QUEUED))
    }

    /// Observation cannot promote queued or revoked work to dispatched work.
    pub(crate) fn is_claimed(&self) -> bool {
        self.0.load(Ordering::SeqCst) == Self::CLAIMED
    }

    /// Claim permission immediately before dispatch. A false result forbids
    /// sending this request, including retries or work deferred to a writer.
    #[must_use]
    pub fn claim(&self) -> bool {
        self.0
            .compare_exchange(
                Self::QUEUED,
                Self::CLAIMED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// Revoke only unclaimed work. Unlike transport cancellation this does
    /// not consume the once-only cancellation notification for a sent frame.
    pub(crate) fn revoke_unsent(&self) -> bool {
        matches!(
            self.0.compare_exchange(
                Self::QUEUED,
                Self::REVOKED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ),
            Ok(_) | Err(Self::REVOKED)
        )
    }

    /// Revoke unsent work, or return true exactly once for a request whose
    /// writer already claimed it and may have sent part or all of the frame.
    fn cancel(&self) -> bool {
        if self.0.compare_exchange(
            Self::QUEUED,
            Self::REVOKED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) != Err(Self::CLAIMED)
        {
            return false;
        }
        self.0
            .compare_exchange(
                Self::CLAIMED,
                Self::ABANDONED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    fn may_have_been_sent(&self) -> bool {
        matches!(
            self.0.load(Ordering::SeqCst),
            Self::CLAIMED | Self::ABANDONED
        )
    }
}

struct StdioRequest {
    id: u64,
    response: StdReceiver<StdioOutcome>,
    dispatch: std::sync::Arc<RequestDispatch>,
}

#[derive(Debug, Clone)]
enum McpStdioError {
    Server(RpcErrorObject),
    Closed(String),
    /// The transport refused the message before writing any of it, so the
    /// peer cannot have observed it. Distinct from `Closed`, which may follow
    /// a dispatch whose effects are unknown.
    Unavailable(String),
    Io(String),
    Backpressure(String),
    Request(String),
    Protocol(String),
}

impl McpStdioError {
    const fn code(&self) -> &'static str {
        match self {
            Self::Server(_) => "MCP_SERVER_ERROR",
            Self::Closed(_) => "MCP_TRANSPORT_CLOSED",
            Self::Unavailable(_) => "MCP_TRANSPORT_UNAVAILABLE",
            Self::Io(_) => "MCP_TRANSPORT_IO",
            Self::Backpressure(_) => "MCP_BACKPRESSURE",
            Self::Request(_) => "MCP_REQUEST_INVALID",
            Self::Protocol(_) => "MCP_PROTOCOL",
        }
    }

    fn message(&self) -> String {
        match self {
            Self::Server(error) => format!("server error {}: {}", error.code, error.message),
            Self::Closed(reason) => format!("transport closed: {reason}"),
            Self::Unavailable(reason) => {
                format!("transport unavailable: {reason}; the message was not sent")
            }
            Self::Io(reason) => format!("transport I/O error: {reason}"),
            Self::Backpressure(reason) => format!("transport backpressure: {reason}"),
            Self::Request(reason) => format!("invalid request: {reason}"),
            Self::Protocol(reason) => format!("protocol error: {reason}"),
        }
    }

    const fn breaks_transport(&self) -> bool {
        !matches!(
            self,
            Self::Server(_) | Self::Backpressure(_) | Self::Request(_)
        )
    }
}

enum WriterCommand {
    Request {
        message: Vec<u8>,
        dispatch: std::sync::Arc<RequestDispatch>,
    },
    Message(Vec<u8>),
    Cancellation(Vec<u8>),
    Close,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TreeCleanupState {
    Pending,
    #[cfg(not(windows))]
    TermSent,
    Killed,
}

struct CappedJsonWriter {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl CappedJsonWriter {
    const fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            exceeded: false,
        }
    }
}

impl Write for CappedJsonWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encoded JSON exceeds configured limit",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn encode_stdio_message(value: &Value) -> std::result::Result<Vec<u8>, McpStdioError> {
    encode_stdio_message_with_limit(value, MAX_STDIO_MESSAGE_BYTES)
}

fn encode_stdio_message_with_limit(
    value: &Value,
    limit: usize,
) -> std::result::Result<Vec<u8>, McpStdioError> {
    let mut writer = CappedJsonWriter::new(limit);
    if let Err(error) = serde_json::to_writer(&mut writer, value) {
        if writer.exceeded {
            return Err(McpStdioError::Request(format!(
                "outbound message exceeds {limit} bytes"
            )));
        }
        return Err(McpStdioError::Request(format!(
            "cannot encode JSON-RPC: {error}"
        )));
    }
    writer.bytes.push(b'\n');
    Ok(writer.bytes)
}

fn try_enqueue_client_command(
    writer_tx: &StdSyncSender<WriterCommand>,
    command: WriterCommand,
) -> std::result::Result<(), McpStdioError> {
    writer_tx.try_send(command).map_err(|error| match error {
        TrySendError::Full(_) => {
            McpStdioError::Backpressure("outbound stdio queue is full".to_string())
        }
        TrySendError::Disconnected(_) => {
            McpStdioError::Unavailable("stdio writer stopped".to_string())
        }
    })
}

fn wake_writer_shutdown(writer_tx: &StdSyncSender<WriterCommand>) {
    let _ = writer_tx.try_send(WriterCommand::Close);
}

fn read_stdio_message(reader: &mut impl BufRead) -> std::io::Result<Option<Value>> {
    read_stdio_message_with_limit(reader, MAX_STDIO_MESSAGE_BYTES)
}

fn read_stdio_message_with_limit(
    reader: &mut impl BufRead,
    limit: usize,
) -> std::io::Result<Option<Value>> {
    let mut message = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if message.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "EOF before newline terminator",
            ));
        }
        if let Some(newline) = available.iter().position(|byte| *byte == b'\n') {
            if message.len().saturating_add(newline) > limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("stdio message exceeds {limit} bytes"),
                ));
            }
            message.extend_from_slice(&available[..newline]);
            reader.consume(newline + 1);
            if message.last() == Some(&b'\r') {
                message.pop();
            }
            let value = serde_json::from_slice(&message).map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid newline-delimited JSON: {error}"),
                )
            })?;
            return Ok(Some(value));
        }
        if message.len().saturating_add(available.len()) > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("stdio message exceeds {limit} bytes"),
            ));
        }
        let consumed = available.len();
        message.extend_from_slice(available);
        reader.consume(consumed);
    }
}

fn valid_server_request_id(id: &Value) -> bool {
    id.is_null() || id.is_string() || id.is_number()
}

fn valid_params(params: Option<&Value>) -> bool {
    params.is_none_or(|value| value.is_object() || value.is_array())
}

// Guard scope is deliberate; tightening drops would change lock-hold semantics.
#[allow(clippy::significant_drop_in_scrutinee)]
fn route_stdio_message(
    message: &Value,
    pending: &StdioPending,
    writer_tx: &StdSyncSender<WriterCommand>,
    roots: &ClientRoots,
) -> std::result::Result<(), McpStdioError> {
    let object = message
        .as_object()
        .ok_or_else(|| McpStdioError::Protocol("JSON-RPC message must be an object".to_string()))?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(McpStdioError::Protocol(
            "JSON-RPC message must declare jsonrpc \"2.0\"".to_string(),
        ));
    }

    let id = object.get("id");
    let method = object.get("method");
    let result = object.get("result");
    let error = object.get("error");

    if let Some(method) = method {
        if !method.is_string() || result.is_some() || error.is_some() {
            return Err(McpStdioError::Protocol(
                "request/notification envelope is malformed".to_string(),
            ));
        }
        if !valid_params(object.get("params")) {
            return Err(McpStdioError::Protocol(
                "request/notification params must be an object or array".to_string(),
            ));
        }
        let Some(id) = id else {
            if method.as_str() == Some("notifications/cancelled") {
                roots.elicitation.cancel(object.get("params"), 0);
            }
            // URL-elicitation completion is advisory. Ignore every such
            // notification, including unknown/duplicate IDs: acceptance only
            // consents to navigation and never authorizes replaying a call.
            return Ok(()); // Valid notification; the reader routes progress.
        };
        if !valid_server_request_id(id) {
            return Err(McpStdioError::Protocol(
                "server request id must be a string, number, or null".to_string(),
            ));
        }
        let Some(response) = roots.route(
            method.as_str().unwrap_or_default(),
            id,
            object.get("params"),
            0,
        ) else {
            return Ok(());
        };
        let encoded = encode_stdio_message(&response)?;
        return writer_tx
            .try_send(WriterCommand::Message(encoded))
            .map_err(|error| match error {
                TrySendError::Full(_) => {
                    McpStdioError::Io("outbound stdio queue is full".to_string())
                }
                TrySendError::Disconnected(_) => {
                    McpStdioError::Closed("stdio writer stopped".to_string())
                }
            });
    }

    let Some(id) = id.and_then(Value::as_u64) else {
        return Err(McpStdioError::Protocol(
            "response id must be an unsigned integer".to_string(),
        ));
    };
    if result.is_some() == error.is_some() {
        return Err(McpStdioError::Protocol(
            "response must contain exactly one of result or error".to_string(),
        ));
    }
    let outcome = if let Some(error) = error {
        let object = error.as_object().ok_or_else(|| {
            McpStdioError::Protocol("response error must be an object".to_string())
        })?;
        let code = object.get("code").and_then(Value::as_i64).ok_or_else(|| {
            McpStdioError::Protocol("response error code must be an integer".to_string())
        })?;
        let message = object
            .get("message")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                McpStdioError::Protocol("response error message must be a string".to_string())
            })?;
        Err(McpStdioError::Server(RpcErrorObject {
            code,
            message: message.to_string(),
            data: object.get("data").cloned(),
        }))
    } else {
        Ok(result.cloned().expect("result presence checked above"))
    };
    if let Some(sender) = lock(pending).remove(&id) {
        let _ = sender.send(outcome);
    }
    // Unknown ids are expected for late responses to locally cancelled
    // requests. They must never complete a different request.
    Ok(())
}

// Ownership is part of the call contract here.
#[allow(clippy::needless_pass_by_value)]
fn fail_pending(pending: &StdioPending, error: McpStdioError) {
    let senders: Vec<_> = lock(pending).drain().map(|(_, sender)| sender).collect();
    for sender in senders {
        let _ = sender.send(Err(error.clone()));
    }
}

// Guard scope is deliberate; tightening drops would change lock-hold semantics.
#[allow(clippy::significant_drop_tightening)]
fn kill_tree_once(pid: u32, cleanup_state: &Mutex<TreeCleanupState>) {
    let mut state = lock(cleanup_state);
    if *state != TreeCleanupState::Killed {
        *state = TreeCleanupState::Killed;
        crate::tools::kill_process_group_tree(Some(pid));
    }
}

// Guard scope is deliberate; tightening drops would change lock-hold semantics.
#[allow(clippy::significant_drop_tightening)]
fn terminate_tree_once(pid: u32, cleanup_state: &Mutex<TreeCleanupState>) {
    let mut state = lock(cleanup_state);
    if *state != TreeCleanupState::Pending {
        return;
    }
    // Windows implements tree discipline with a kill-on-close Job. Sending
    // TERM consumes that Job and terminates the whole tree, so a later
    // PID-based fallback would target stale identities rather than escalate.
    #[cfg(windows)]
    {
        *state = TreeCleanupState::Killed;
    }
    #[cfg(not(windows))]
    {
        *state = TreeCleanupState::TermSent;
    }
    crate::tools::terminate_process_group_tree(Some(pid));
}

fn stop_connection(
    pending: &StdioPending,
    alive: &AtomicBool,
    closing: &AtomicBool,
    tree_cleanup_state: &Mutex<TreeCleanupState>,
    pid: u32,
    error: McpStdioError,
) {
    alive.store(false, Ordering::SeqCst);
    fail_pending(pending, error);
    if !closing.load(Ordering::SeqCst) {
        kill_tree_once(pid, tree_cleanup_state);
    }
}

struct ReaderConnectionStop<'a> {
    writer_tx: &'a StdSyncSender<WriterCommand>,
    pending: &'a StdioPending,
    alive: &'a AtomicBool,
    closing: &'a AtomicBool,
    tree_cleanup_state: &'a Mutex<TreeCleanupState>,
    pid: u32,
}

impl ReaderConnectionStop<'_> {
    fn finish(self, error: McpStdioError, wake_writer: impl FnOnce(&StdSyncSender<WriterCommand>)) {
        // Publish the stopped state before the best-effort queue wake. If the
        // bounded queue is full, every queued write variant observes `alive`
        // and exits; if the writer drains first, Close wakes its recv.
        self.alive.store(false, Ordering::SeqCst);
        wake_writer(self.writer_tx);
        stop_connection(
            self.pending,
            self.alive,
            self.closing,
            self.tree_cleanup_state,
            self.pid,
            error,
        );
    }
}

fn stop_reader_connection(
    writer_tx: &StdSyncSender<WriterCommand>,
    pending: &StdioPending,
    alive: &AtomicBool,
    closing: &AtomicBool,
    tree_cleanup_state: &Mutex<TreeCleanupState>,
    pid: u32,
    error: McpStdioError,
) {
    ReaderConnectionStop {
        writer_tx,
        pending,
        alive,
        closing,
        tree_cleanup_state,
        pid,
    }
    .finish(error, wake_writer_shutdown);
}

// Ownership is part of the call contract here.
#[allow(clippy::needless_pass_by_value)]
fn writer_loop(
    mut stdin: impl Write,
    writer_rx: StdReceiver<WriterCommand>,
    pending: std::sync::Arc<StdioPending>,
    alive: std::sync::Arc<AtomicBool>,
    closing: std::sync::Arc<AtomicBool>,
    tree_cleanup_state: std::sync::Arc<Mutex<TreeCleanupState>>,
    pid: u32,
) {
    while let Ok(command) = writer_rx.recv() {
        match command {
            WriterCommand::Request { message, dispatch } => {
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                if !dispatch.claim() {
                    continue;
                }
                if let Err(error) = stdin.write_all(&message).and_then(|()| stdin.flush()) {
                    stop_connection(
                        &pending,
                        &alive,
                        &closing,
                        &tree_cleanup_state,
                        pid,
                        McpStdioError::Io(format!("stdio write failed: {error}")),
                    );
                    return;
                }
            }
            WriterCommand::Message(message) => {
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                if let Err(error) = stdin.write_all(&message).and_then(|()| stdin.flush()) {
                    stop_connection(
                        &pending,
                        &alive,
                        &closing,
                        &tree_cleanup_state,
                        pid,
                        McpStdioError::Io(format!("stdio write failed: {error}")),
                    );
                    return;
                }
            }
            WriterCommand::Cancellation(message) => {
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                if let Err(error) = stdin.write_all(&message).and_then(|()| stdin.flush()) {
                    stop_connection(
                        &pending,
                        &alive,
                        &closing,
                        &tree_cleanup_state,
                        pid,
                        McpStdioError::Io(format!("stdio cancellation write failed: {error}")),
                    );
                    return;
                }
            }
            WriterCommand::Close => return,
        }
    }
}

fn classify_read_error(error: &std::io::Error) -> McpStdioError {
    match error.kind() {
        std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof => {
            McpStdioError::Protocol(error.to_string())
        }
        _ => McpStdioError::Io(format!("stdio read failed: {error}")),
    }
}

// Ownership is part of the call contract here.
#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
fn reader_loop(
    stdout: impl Read,
    writer_tx: StdSyncSender<WriterCommand>,
    pending: std::sync::Arc<StdioPending>,
    progress: std::sync::Arc<ProgressRegistry>,
    roots: std::sync::Arc<ClientRoots>,
    tools_list_changed: std::sync::Arc<AtomicBool>,
    alive: std::sync::Arc<AtomicBool>,
    closing: std::sync::Arc<AtomicBool>,
    tree_cleanup_state: std::sync::Arc<Mutex<TreeCleanupState>>,
    pid: u32,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        if !alive.load(Ordering::SeqCst) {
            return;
        }
        match read_stdio_message(&mut reader) {
            Ok(Some(message)) => {
                // BufReader may already own another complete frame when a
                // concurrent close cancels its underlying pipe.
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                if let Err(error) = route_stdio_message(&message, &pending, &writer_tx, &roots) {
                    stop_reader_connection(
                        &writer_tx,
                        &pending,
                        &alive,
                        &closing,
                        &tree_cleanup_state,
                        pid,
                        error,
                    );
                    return;
                }
                progress.publish(&message, 0);
                if let Some(updates) = roots.updates.get() {
                    updates.publish(&message, 0);
                }
                if message.get("method").and_then(Value::as_str)
                    == Some("notifications/tools/list_changed")
                    && message.get("id").is_none()
                {
                    tools_list_changed.store(true, Ordering::Release);
                }
            }
            Ok(None) => {
                stop_reader_connection(
                    &writer_tx,
                    &pending,
                    &alive,
                    &closing,
                    &tree_cleanup_state,
                    pid,
                    McpStdioError::Closed("server closed stdout (EOF)".to_string()),
                );
                return;
            }
            Err(error) => {
                let error = classify_read_error(&error);
                stop_reader_connection(
                    &writer_tx,
                    &pending,
                    &alive,
                    &closing,
                    &tree_cleanup_state,
                    pid,
                    error,
                );
                return;
            }
        }
    }
}

const fn is_bidi_control(character: char) -> bool {
    matches!(
        character,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn sanitize_stderr(chunk: &str) -> String {
    use std::fmt::Write as _;

    let mut sanitized = String::with_capacity(chunk.len());
    for character in chunk.chars() {
        if character == '\n' || character == '\t' {
            sanitized.push(character);
        } else if character.is_control() || is_bidi_control(character) {
            let _ = write!(sanitized, "\\u{{{:x}}}", u32::from(character));
        } else {
            sanitized.push(character);
        }
    }
    sanitized
}

struct McpStdioClient {
    child: Mutex<ProcessGuard>,
    pid: u32,
    writer_tx: StdSyncSender<WriterCommand>,
    pending: std::sync::Arc<StdioPending>,
    progress: std::sync::Arc<ProgressRegistry>,
    roots: std::sync::Arc<ClientRoots>,
    tools_list_changed: std::sync::Arc<AtomicBool>,
    next_id: AtomicU64,
    alive: std::sync::Arc<AtomicBool>,
    closing: std::sync::Arc<AtomicBool>,
    tree_cleanup_state: std::sync::Arc<Mutex<TreeCleanupState>>,
    stderr_tail: std::sync::Arc<Mutex<PublicTailBuffer>>,
}

impl McpStdioClient {
    #[allow(clippy::too_many_lines)]
    fn spawn(command: &str, args: &[String], env: &[(String, String)], cwd: &Path) -> Result<Self> {
        let mut command_builder = crate::tools::command_with_default_sigpipe_in_dir(command, cwd)
            .map_err(|error| {
            tool_err(
                "MCP_SERVER_MISSING",
                format!("failed to prepare MCP server {command:?}: {error}"),
            )
        })?;
        command_builder
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear();
        for &variable in MCP_ENV_ALLOWLIST {
            if let Some(value) = std::env::var_os(variable) {
                command_builder.env(variable, value);
            }
        }
        command_builder.envs(
            env.iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
        crate::tools::isolate_command_process_group(&mut command_builder);
        let alive = std::sync::Arc::new(AtomicBool::new(true));
        #[cfg(windows)]
        let pipes =
            cancellable_stdio::prepare_command(&mut command_builder, &alive).map_err(|error| {
                tool_err(
                    "MCP_TRANSPORT_IO",
                    format!("failed to prepare cancellable MCP stdio pipes: {error}"),
                )
            })?;
        let child = crate::tools::spawn_command_with_job_discipline(&mut command_builder).map_err(
            |error| {
                tool_err(
                    "MCP_SERVER_MISSING",
                    format!("failed to spawn MCP server {command:?}: {error}"),
                )
            },
        )?;
        // Caller-supplied Stdio handles remain in Command after spawn. Keeping
        // them here would suppress EOF even after the server closes its ends.
        drop(command_builder);
        #[cfg(not(windows))]
        let mut child = child;
        let pid = child.id();
        #[cfg(not(windows))]
        let Some(stdin) = child.stdin.take() else {
            let mut guard = ProcessGuard::new(child, ProcessCleanupMode::ProcessGroupTree);
            let _ = guard.kill();
            return Err(tool_err(
                "MCP_TRANSPORT_IO",
                "spawned MCP server has no stdin",
            ));
        };
        #[cfg(not(windows))]
        let Some(stdout) = child.stdout.take() else {
            let mut guard = ProcessGuard::new(child, ProcessCleanupMode::ProcessGroupTree);
            let _ = guard.kill();
            return Err(tool_err(
                "MCP_TRANSPORT_IO",
                "spawned MCP server has no stdout",
            ));
        };
        #[cfg(not(windows))]
        let Some(stderr) = child.stderr.take() else {
            let mut guard = ProcessGuard::new(child, ProcessCleanupMode::ProcessGroupTree);
            let _ = guard.kill();
            return Err(tool_err(
                "MCP_TRANSPORT_IO",
                "spawned MCP server has no stderr",
            ));
        };
        #[cfg(windows)]
        let (stdin, stdout, stderr) = (pipes.stdin, pipes.stdout, pipes.stderr);

        let pending = std::sync::Arc::new(Mutex::new(HashMap::new()));
        let progress = std::sync::Arc::new(ProgressRegistry::default());
        let roots = std::sync::Arc::new(ClientRoots::default());
        let tools_list_changed = std::sync::Arc::new(AtomicBool::new(false));
        let closing = std::sync::Arc::new(AtomicBool::new(false));
        let tree_cleanup_state = std::sync::Arc::new(Mutex::new(TreeCleanupState::Pending));
        let stderr_tail = std::sync::Arc::new(Mutex::new(PublicTailBuffer::new()));
        let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel(STDIO_WRITER_QUEUE_CAP);
        let mut child_guard = ProcessGuard::new(child, ProcessCleanupMode::ChildOnly);

        // An escaped descendant can retain any of the three pipe ends after
        // process-tree cleanup. Prepare every parent endpoint before handing
        // ownership to a worker, while the child is still guarded locally.
        #[cfg(unix)]
        let (stdin, stdout, stderr) = {
            let pipes =
                cancellable_stdio::prepare(stdin, stdout, stderr, &alive).map_err(|error| {
                    alive.store(false, Ordering::SeqCst);
                    kill_tree_once(pid, &tree_cleanup_state);
                    let _ = child_guard.kill();
                    tool_err(
                        "MCP_TRANSPORT_IO",
                        format!("failed to prepare cancellable MCP stdio pipes: {error}"),
                    )
                })?;
            (pipes.stdin, pipes.stdout, pipes.stderr)
        };

        let writer_thread = {
            let pending = std::sync::Arc::clone(&pending);
            let alive = std::sync::Arc::clone(&alive);
            let closing = std::sync::Arc::clone(&closing);
            let tree_cleanup_state = std::sync::Arc::clone(&tree_cleanup_state);
            std::thread::Builder::new()
                .name("pi-mcp-stdio-writer".to_string())
                .spawn(move || {
                    writer_loop(
                        stdin,
                        writer_rx,
                        pending,
                        alive,
                        closing,
                        tree_cleanup_state,
                        pid,
                    );
                })
        };
        let _writer_thread = match writer_thread {
            Ok(thread) => thread, // ubs:ignore intentional process-lifetime thread
            Err(error) => {
                crate::tools::kill_process_group_tree(Some(pid));
                let _ = child_guard.kill();
                return Err(tool_err(
                    "MCP_TRANSPORT_IO",
                    format!("failed to start MCP stdio writer thread: {error}"),
                ));
            }
        };
        let reader_thread = {
            let writer_tx = writer_tx.clone();
            let pending = std::sync::Arc::clone(&pending);
            let progress = std::sync::Arc::clone(&progress);
            let roots = std::sync::Arc::clone(&roots);
            let tools_list_changed = std::sync::Arc::clone(&tools_list_changed);
            let alive = std::sync::Arc::clone(&alive);
            let closing = std::sync::Arc::clone(&closing);
            let tree_cleanup_state = std::sync::Arc::clone(&tree_cleanup_state);
            std::thread::Builder::new()
                .name("pi-mcp-stdio-reader".to_string())
                .spawn(move || {
                    reader_loop(
                        stdout,
                        writer_tx,
                        pending,
                        progress,
                        roots,
                        tools_list_changed,
                        alive,
                        closing,
                        tree_cleanup_state,
                        pid,
                    );
                })
        };
        let _reader_thread = match reader_thread {
            Ok(thread) => thread, // ubs:ignore intentional process-lifetime thread
            Err(error) => {
                alive.store(false, Ordering::SeqCst);
                wake_writer_shutdown(&writer_tx);
                kill_tree_once(pid, &tree_cleanup_state);
                let _ = child_guard.kill();
                return Err(tool_err(
                    "MCP_TRANSPORT_IO",
                    format!("failed to start MCP stdio reader thread: {error}"),
                ));
            }
        };
        let stderr_thread = {
            let stderr_tail = std::sync::Arc::clone(&stderr_tail);
            std::thread::Builder::new()
                .name("pi-mcp-stderr".to_string())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    let mut bytes = [0u8; 4096];
                    loop {
                        match reader.read(&mut bytes) {
                            Ok(0) | Err(_) => return,
                            Ok(count) => {
                                let chunk = String::from_utf8_lossy(&bytes[..count]);
                                lock(&stderr_tail).push(&sanitize_stderr(&chunk));
                            }
                        }
                    }
                })
        };
        let _stderr_thread = match stderr_thread {
            Ok(thread) => thread, // ubs:ignore intentional process-lifetime thread
            Err(error) => {
                alive.store(false, Ordering::SeqCst);
                wake_writer_shutdown(&writer_tx);
                kill_tree_once(pid, &tree_cleanup_state);
                let _ = child_guard.kill();
                return Err(tool_err(
                    "MCP_TRANSPORT_IO",
                    format!("failed to start MCP stderr reader thread: {error}"),
                ));
            }
        };

        Ok(Self {
            child: Mutex::new(child_guard),
            pid,
            writer_tx,
            pending,
            progress,
            roots,
            tools_list_changed,
            next_id: AtomicU64::new(1),
            alive,
            closing,
            tree_cleanup_state,
            stderr_tail,
        })
    }

    fn enqueue(&self, command: WriterCommand) -> std::result::Result<(), McpStdioError> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err(McpStdioError::Unavailable(
                "server transport is not alive".to_string(),
            ));
        }
        try_enqueue_client_command(&self.writer_tx, command)
    }

    fn request(
        &self,
        method: &str,
        params: Value,
        dispatch: std::sync::Arc<RequestDispatch>,
    ) -> std::result::Result<StdioRequest, McpStdioError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        if id == u64::MAX {
            self.abort();
            return Err(McpStdioError::Request(
                "request id space exhausted".to_string(),
            ));
        }
        let mut message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        });
        append_client_params(&mut message, params)?;
        let encoded = encode_stdio_message(&message)?;
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        lock(&self.pending).insert(id, sender);
        if let Err(error) = self.enqueue(WriterCommand::Request {
            message: encoded,
            dispatch: std::sync::Arc::clone(&dispatch),
        }) {
            dispatch.cancel();
            lock(&self.pending).remove(&id);
            return Err(error);
        }
        Ok(StdioRequest {
            id,
            response: receiver,
            dispatch,
        })
    }

    fn notify(&self, method: &str, params: Value) -> std::result::Result<(), McpStdioError> {
        let mut message = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        append_client_params(&mut message, params)?;
        self.enqueue(WriterCommand::Message(encode_stdio_message(&message)?))
    }

    fn cancel_request(&self, id: u64, dispatch: &RequestDispatch, send_notification: bool) {
        // Revoke before removing the waiter: the writer must not gain
        // permission to send an abandoned frame during cancellation cleanup.
        let cancel_dispatched = dispatch.cancel();
        lock(&self.pending).remove(&id);
        if cancel_dispatched && send_notification && self.alive.load(Ordering::SeqCst) {
            let cancellation = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {
                    "requestId": id,
                    "reason": "request timed out or was cancelled",
                },
            });
            if let Ok(encoded) = encode_stdio_message(&cancellation) {
                let _ = self
                    .writer_tx
                    .try_send(WriterCommand::Cancellation(encoded));
            }
        }
    }

    fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        let child_status = lock(&self.child).try_wait_child();
        match child_status {
            Ok(Some(status)) => {
                stop_reader_connection(
                    &self.writer_tx,
                    &self.pending,
                    &self.alive,
                    &self.closing,
                    &self.tree_cleanup_state,
                    self.pid,
                    McpStdioError::Closed(format!("server process exited with {status}")),
                );
                false
            }
            Err(error) => {
                stop_reader_connection(
                    &self.writer_tx,
                    &self.pending,
                    &self.alive,
                    &self.closing,
                    &self.tree_cleanup_state,
                    self.pid,
                    McpStdioError::Io(format!("failed to inspect server process: {error}")),
                );
                false
            }
            Ok(None) => true,
        }
    }

    fn child_exited(&self) -> bool {
        matches!(lock(&self.child).try_wait_child(), Ok(Some(_)))
    }

    fn begin_close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.alive.store(false, Ordering::SeqCst);
        fail_pending(
            &self.pending,
            McpStdioError::Closed("client closed the transport".to_string()),
        );
        wake_writer_shutdown(&self.writer_tx);
    }

    fn terminate_tree(&self) {
        terminate_tree_once(self.pid, &self.tree_cleanup_state);
    }

    fn abort(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.alive.store(false, Ordering::SeqCst);
        if let Some(updates) = self.roots.updates.get() {
            updates.retire(0);
        }
        fail_pending(
            &self.pending,
            McpStdioError::Closed("client aborted the transport".to_string()),
        );
        wake_writer_shutdown(&self.writer_tx);
        let mut child = lock(&self.child);
        kill_tree_once(self.pid, &self.tree_cleanup_state);
        let _ = child.kill();
    }

    fn stderr_tail(&self) -> String {
        lock(&self.stderr_tail).tail()
    }
}

fn append_client_params(
    message: &mut Value,
    params: Value,
) -> std::result::Result<(), McpStdioError> {
    if params.is_null() {
        return Ok(());
    }
    if !params.is_object() && !params.is_array() {
        return Err(McpStdioError::Request(
            "outbound params must be an object, array, or null".to_string(),
        ));
    }
    message["params"] = params;
    Ok(())
}

struct PendingStdioRequest<'a> {
    client: &'a McpStdioClient,
    id: u64,
    dispatch: std::sync::Arc<RequestDispatch>,
    send_cancellation: bool,
    armed: bool,
}

impl PendingStdioRequest<'_> {
    async fn finish_cancellation(&mut self) {
        self.client
            .cancel_request(self.id, &self.dispatch, self.send_cancellation);
        if self.dispatch.may_have_been_sent() {
            if self.send_cancellation {
                let cx = crate::agent_cx::AgentCx::for_current_or_request();
                let now = cx
                    .cx()
                    .timer_driver()
                    .map_or_else(asupersync::time::wall_now, |timer| timer.now());
                asupersync::time::sleep(now, STDIO_CANCEL_GRACE).await;
            }
            self.client.abort();
        }
        self.disarm();
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingStdioRequest<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.client
                .cancel_request(self.id, &self.dispatch, self.send_cancellation);
            if self.dispatch.may_have_been_sent() {
                self.client.abort();
            }
        }
    }
}

struct StdioAbortGuard<'a> {
    client: &'a McpStdioClient,
    armed: bool,
}

impl StdioAbortGuard<'_> {
    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StdioAbortGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.client.abort();
        }
    }
}

impl Drop for McpStdioClient {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Newline-delimited JSON-RPC over a spawned child process with an env
/// allowlist and process-tree cleanup.
pub struct StdioTransport {
    rpc: McpStdioClient,
    task_capabilities: Mutex<TaskCapabilities>,
}

impl StdioTransport {
    /// Spawn the server with the MCP env allowlist (no ambient secrets).
    ///
    /// # Errors
    ///
    /// Fails when the command cannot be spawned.
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
    ) -> Result<Self> {
        let rpc = McpStdioClient::spawn(command, args, env, cwd)?;
        Ok(Self {
            rpc,
            task_capabilities: Mutex::new(TaskCapabilities::default()),
        })
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    fn configure_workspace_root(&self, workspace: &Path) -> Result<()> {
        self.rpc.roots.configure(workspace)
    }

    fn configure_context_updates(
        &self,
        inbox: std::sync::Arc<super::updates::ContextUpdates>,
    ) -> Result<()> {
        self.rpc.roots.configure_context_updates(inbox)
    }

    fn context_update_connection(&self) -> Option<&super::updates::ContextUpdateConnection> {
        self.rpc.roots.updates.get()
    }

    fn client_capabilities(&self) -> Value {
        self.rpc.roots.capabilities()
    }

    fn task_capabilities(&self) -> TaskCapabilities {
        *lock(&self.task_capabilities)
    }

    fn record_initialize_result(&self, result: &Value) -> Result<()> {
        validate_initialize_result(result)?;
        let capabilities = super::updates::UpdateCapabilities::from_initialize(result)?;
        *lock(&self.task_capabilities) = TaskCapabilities::from_initialize(result)?;
        if let Some(updates) = self.rpc.roots.updates.get() {
            updates.initialize(0, capabilities)?;
        }
        Ok(())
    }

    fn cancel_task(&self, task_id: &str, generation: u64) {
        if generation != 0
            || !self.task_capabilities().cancel
            || !task_cleanup_has_authority(task_id)
            || !self.rpc.alive.load(Ordering::SeqCst)
        {
            return;
        }
        let Ok(id) = self
            .rpc
            .next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        else {
            return;
        };
        let frame = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tasks/cancel",
            "params": {"taskId": task_id},
        });
        if let Ok(encoded) = encode_stdio_message(&frame) {
            // No pending waiter is retained. A late response is ignored like
            // any other already-retired request. The bounded writer queue and
            // process teardown remain authoritative if it cannot be sent.
            let _ = self
                .rpc
                .writer_tx
                .try_send(WriterCommand::Cancellation(encoded));
        }
    }

    fn progress_registry(&self) -> Option<&std::sync::Arc<ProgressRegistry>> {
        Some(&self.rpc.progress)
    }

    fn elicitation_registry(
        &self,
    ) -> Option<&std::sync::Arc<super::elicitation::ElicitationRegistry>> {
        Some(&self.rpc.roots.elicitation)
    }

    async fn respond_to_server_request(&self, response: Value, generation: u64) -> Result<()> {
        if generation != 0 || !self.is_alive() {
            return Err(tool_err(
                "MCP_TRANSPORT_CLOSED",
                "elicitation connection is closed",
            ));
        }
        let encoded = encode_stdio_message(&response)
            .map_err(|error| tool_err(error.code(), error.message()))?;
        self.rpc
            .writer_tx
            .try_send(WriterCommand::Message(encoded))
            .map_err(|_| {
                tool_err(
                    "MCP_TRANSPORT_IO",
                    "elicitation response writer is unavailable",
                )
            })
    }

    fn take_tools_list_changed(&self) -> bool {
        self.rpc.tools_list_changed.swap(false, Ordering::AcqRel)
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.request_with_dispatch(
            method,
            params,
            timeout,
            std::sync::Arc::new(RequestDispatch::new()),
        )
        .await
    }

    async fn request_with_dispatch(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        dispatch: std::sync::Arc<RequestDispatch>,
    ) -> Result<Value> {
        let owner = crate::agent_cx::AgentCx::for_current_or_request();
        owner
            .checkpoint()
            .map_err(|_| tool_err("MCP_CANCELLED", "cancelled before request dispatch"))?;
        if timeout.is_zero() {
            return Err(tool_err("MCP_TIMEOUT", "request timed out before dispatch"));
        }
        let send_cancellation = request_allows_cancellation_notification(method, &params);
        let StdioRequest {
            id,
            response,
            dispatch,
        } = self
            .rpc
            .request(method, params, dispatch)
            .map_err(|error| tool_err(error.code(), error.message()))?;
        let mut pending_request = PendingStdioRequest {
            client: &self.rpc,
            id,
            dispatch: std::sync::Arc::clone(&dispatch),
            send_cancellation,
            armed: true,
        };
        let outcome = await_completion(response, timeout, || {
            self.rpc.cancel_request(id, &dispatch, send_cancellation);
        })
        .await;
        match outcome {
            Ok(Ok(value)) => {
                pending_request.disarm();
                if method == "initialize"
                    && let Err(error) = self.record_initialize_result(&value)
                {
                    self.rpc.abort();
                    return Err(error);
                }
                Ok(value)
            }
            Ok(Err(error)) => {
                if error.breaks_transport() {
                    self.rpc.abort();
                }
                pending_request.disarm();
                Err(tool_err(error.code(), error.message()))
            }
            Err(CompletionWaitError::Timeout) => {
                pending_request.finish_cancellation().await;
                Err(tool_err(
                    "MCP_TIMEOUT",
                    format!("request timed out after {} ms", timeout.as_millis()),
                ))
            }
            Err(CompletionWaitError::Cancelled) => {
                pending_request.finish_cancellation().await;
                Err(tool_err("MCP_CANCELLED", "cancelled by ambient context"))
            }
            Err(CompletionWaitError::Closed) => {
                self.rpc.abort();
                pending_request.disarm();
                Err(tool_err(
                    "MCP_TRANSPORT_CLOSED",
                    "completion channel dropped (server died)",
                ))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.rpc
            .notify(method, params)
            .map_err(|error| tool_err(error.code(), error.message()))
    }

    fn is_alive(&self) -> bool {
        self.rpc.is_alive()
    }

    fn abort(&self) {
        self.rpc.abort();
    }

    async fn close(&self) {
        let mut abort_guard = StdioAbortGuard {
            client: &self.rpc,
            armed: true,
        };
        self.rpc.begin_close();
        if wait_for_child_exit(&self.rpc, STDIO_CLOSE_GRACE).await {
            self.rpc.abort();
            abort_guard.disarm();
            return;
        }
        self.rpc.terminate_tree();
        if wait_for_child_exit(&self.rpc, STDIO_TERM_GRACE).await {
            self.rpc.abort();
            abort_guard.disarm();
            return;
        }
        self.rpc.abort();
        abort_guard.disarm();
    }

    fn diagnostics_tail(&self) -> String {
        self.rpc.stderr_tail()
    }
}

async fn wait_for_child_exit(client: &McpStdioClient, budget: Duration) -> bool {
    let cx = crate::agent_cx::AgentCx::for_current_or_request();
    let start = cx
        .cx()
        .timer_driver()
        .map_or_else(asupersync::time::wall_now, |timer| timer.now());
    loop {
        if client.child_exited() {
            return true;
        }
        let now = cx
            .cx()
            .timer_driver()
            .map_or_else(asupersync::time::wall_now, |timer| timer.now());
        if Duration::from_nanos(now.duration_since(start)) >= budget {
            return false;
        }
        asupersync::time::sleep(now, Duration::from_millis(10)).await;
    }
}

// ============================================================================
// Streamable HTTP transport
// ============================================================================

/// Streamable HTTP MCP transport.
///
/// POST per message; the response may be a single JSON document or an SSE
/// stream of JSON-RPC messages. The `Mcp-Session-Id` from the initialize
/// response is replayed on later calls.
pub struct HttpTransport {
    client: crate::http::client::Client,
    url: String,
    headers: Vec<(String, String)>,
    authentication: Option<super::auth::AuthBinding>,
    session: Mutex<HttpSessionState>,
    authentication_failed: AtomicBool,
    progress: std::sync::Arc<ProgressRegistry>,
    roots: ClientRoots,
    tools_list_changed_generation: AtomicU64,
    next_id: AtomicU64,
    alive: std::sync::atomic::AtomicBool,
    listener_started: AtomicBool,
    session_changed: asupersync::sync::Notify,
    abort_notify: asupersync::sync::Notify,
    lane: std::sync::Arc<asupersync::sync::Mutex<()>>,
}

#[derive(Default)]
struct HttpSessionState {
    generation: u64,
    session_id: Option<String>,
    protocol_version: Option<String>,
    initialize_params: Option<Value>,
    task_capabilities: TaskCapabilities,
    // Negotiating a protocol version does not finish the handshake. The
    // independent GET listener must wait for the initialized notification.
    initialized: bool,
}

#[derive(Clone)]
struct HttpWireState {
    generation: u64,
    session_id: Option<String>,
    protocol_version: Option<String>,
}

struct HttpCancellationDispatch {
    client: crate::http::client::Client,
    url: String,
    headers: Vec<(String, String)>,
    authentication: Option<super::auth::AuthBinding>,
    wire_state: HttpWireState,
    request_id: u64,
    task_id: Option<String>,
}

impl HttpCancellationDispatch {
    async fn send(self) -> Result<()> {
        HttpTransport::run_with_deadline(
            self.send_inner(),
            HTTP_CANCEL_TIMEOUT,
            "HTTP cancellation",
        )
        .await
    }

    async fn send_inner(self) -> Result<()> {
        let is_task = self.task_id.is_some();
        let frame = self.task_id.as_ref().map_or_else(
            || {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": {
                        "requestId": self.request_id,
                        "reason": "request timed out or was cancelled",
                    },
                })
            },
            |task_id| {
                serde_json::json!({
                    "jsonrpc": "2.0", "id": self.request_id, "method": "tasks/cancel",
                    "params": {"taskId": task_id},
                })
            },
        );
        let mut request = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        for (name, value) in self.headers {
            request = request.header(name, value);
        }
        if let Some(session_id) = self.wire_state.session_id {
            request = request.header("Mcp-Session-Id", session_id);
        }
        if let Some(protocol_version) = self.wire_state.protocol_version {
            request = request.header("Mcp-Protocol-Version", protocol_version);
        }
        if let Some(authentication) = &self.authentication
            && let Some(value) = authentication.authorization_header(false).await?
        {
            request = request.try_header("Authorization", value)?;
        }
        let response = request
            .json(&frame)
            .map_err(|err| tool_err("MCP_TRANSPORT_IO", format!("encode cancellation: {err}")))?
            .timeout(HTTP_CANCEL_TIMEOUT)
            .send()
            .await
            .map_err(|err| tool_err("MCP_TRANSPORT_IO", format!("send cancellation: {err}")))?;
        let status = response.status();
        reject_authentication_status(status)?;
        if is_task {
            // Cleanup is a bounded delivery attempt, not an acknowledged task
            // outcome. Do not run server requests from a cleanup response or
            // wait for an SSE body; the original owner has already withdrawn.
            return if status == 200 {
                Ok(())
            } else {
                Err(tool_err(
                    "MCP_PROTOCOL",
                    format!("task cancellation received HTTP {status}"),
                ))
            };
        }
        if status != 202 {
            return Err(tool_err(
                "MCP_PROTOCOL",
                format!("cancellation notification expected HTTP 202, received {status}"),
            ));
        }
        let body = response.bytes_limited(1).await.map_err(|err| {
            tool_err(
                "MCP_PROTOCOL",
                format!("cancellation response body was not empty: {err}"),
            )
        })?;
        if body.is_empty() {
            Ok(())
        } else {
            Err(tool_err(
                "MCP_PROTOCOL",
                "HTTP 202 cancellation response must have no body",
            ))
        }
    }
}

struct HttpSessionDeleteDispatch {
    client: crate::http::client::Client,
    url: String,
    headers: Vec<(String, String)>,
    authentication: Option<super::auth::AuthBinding>,
    wire_state: HttpWireState,
}

impl HttpSessionDeleteDispatch {
    async fn send(self, timeout: Duration) -> Result<()> {
        let Some(session_id) = self.wire_state.session_id else {
            return Ok(());
        };
        let mut request = self.client.delete(&self.url);
        for (name, value) in self.headers {
            request = request.header(name, value);
        }
        request = request.header("Mcp-Session-Id", session_id);
        // A server may assign a session in initialize response headers before
        // its body can be validated. That provisional state deliberately has
        // no negotiated version (so the GET supervisor stays dormant), but a
        // cleanup DELETE still identifies the version the client proposed.
        let protocol_version = self
            .wire_state
            .protocol_version
            .unwrap_or_else(|| MCP_PROTOCOL_VERSION.to_string());
        request = request.header("Mcp-Protocol-Version", protocol_version);
        HttpTransport::run_with_deadline(
            async move {
                if let Some(authentication) = &self.authentication
                    && let Some(value) = authentication.authorization_header(false).await?
                {
                    request = request.try_header("Authorization", value)?;
                }
                let response = request.no_timeout().send().await.map_err(|err| {
                    tool_err("MCP_TRANSPORT_IO", format!("terminate HTTP session: {err}"))
                })?;
                let status = response.status();
                reject_authentication_status(status)?;
                if (200..300).contains(&status) || status == 405 {
                    // Session teardown is complete once the status arrives.
                    // The body is non-semantic and must not extend close time.
                    return Ok(());
                }
                let body = response.text_limited(4096).await.unwrap_or_default();
                Err(tool_err(
                    "MCP_HTTP_STATUS",
                    format!("HTTP {status} terminating session: {}", body.trim()),
                ))
            },
            timeout,
            "HTTP session termination",
        )
        .await
    }
}

/// Own the in-progress optional listener activation until its supervisor is
/// spawned. Dropping an activation while the first GET waits for headers must
/// leave a live transport free to retry.
struct PendingHttpListener<'a> {
    started: &'a AtomicBool,
    armed: bool,
}

impl Drop for PendingHttpListener<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.started.store(false, Ordering::Release);
        }
    }
}

struct PendingHttpRequest<'a> {
    transport: &'a HttpTransport,
    cancellation: Option<HttpCancellationDispatch>,
    runtime: Option<asupersync::runtime::RuntimeHandle>,
    armed: bool,
}

impl PendingHttpRequest<'_> {
    fn disarm(&mut self) {
        self.armed = false;
        self.cancellation = None;
    }

    async fn cancel_and_abort(&mut self) {
        let cancellation = self.cancellation.take();
        self.transport.abort();
        self.armed = false;
        if let Some(cancellation) = cancellation {
            let _ = cancellation.send().await;
        }
    }
}

impl Drop for PendingHttpRequest<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let cancellation = self.cancellation.take();
        self.armed = false;
        self.transport.abort();
        if let (Some(runtime), Some(cancellation)) = (self.runtime.take(), cancellation) {
            let _ = runtime.try_spawn(async move {
                let _ = cancellation.send().await;
            });
        }
    }
}

#[derive(Default)]
struct HttpSseCursor {
    seen_ids: HashSet<String>,
    last_event_id: Option<String>,
    resume_safe: bool,
    retry_ms: Option<u64>,
    response_bytes: usize,
}

impl HttpSseCursor {
    fn observe_retry(&mut self, retry_ms: Option<u64>) {
        if retry_ms.is_some() {
            self.retry_ms = retry_ms;
        }
    }

    fn reconnect_delay(&self) -> Duration {
        self.retry_ms
            .map_or(HTTP_SSE_DEFAULT_RETRY, Duration::from_millis)
            .max(HTTP_SSE_MIN_RETRY)
    }

    fn charge_response_bytes(&mut self, bytes: usize) -> Result<()> {
        self.response_bytes = self
            .response_bytes
            .checked_add(bytes)
            .ok_or_else(|| tool_err("MCP_PROTOCOL", "SSE response byte count overflowed"))?;
        if self.response_bytes > MAX_HTTP_BODY {
            return Err(tool_err(
                "MCP_PROTOCOL",
                format!("SSE response exceeded {MAX_HTTP_BODY} bytes across resumptions"),
            ));
        }
        Ok(())
    }

    fn accept(&mut self, event: &crate::sse::SseEvent) -> Result<bool> {
        self.observe_retry(event.retry);
        let Some(event_id) = event.id.as_deref().filter(|_| event.id_was_explicit) else {
            // Without an id there is no checkpoint beyond this event. If it
            // contains a server request, resuming from an earlier id could
            // repeat the response side effect.
            self.resume_safe = false;
            return Ok(true);
        };
        if event_id.is_empty() {
            return Err(tool_err(
                "MCP_PROTOCOL",
                "MCP SSE event id must not be empty",
            ));
        }
        super::config::validate_http_header_value(event_id)
            .map_err(|err| tool_err("MCP_PROTOCOL", format!("invalid MCP SSE event id: {err}")))?;
        if self.seen_ids.contains(event_id) {
            return Ok(false);
        }
        if self.seen_ids.len() >= MAX_HTTP_SSE_EVENT_IDS {
            return Err(tool_err(
                "MCP_PROTOCOL",
                format!(
                    "MCP SSE stream exceeded the {MAX_HTTP_SSE_EVENT_IDS}-event id safety bound"
                ),
            ));
        }
        self.seen_ids.insert(event_id.to_string());
        self.last_event_id = Some(event_id.to_string());
        self.resume_safe = true;
        Ok(true)
    }

    fn resume_id(&self) -> Option<&str> {
        self.resume_safe
            .then_some(self.last_event_id.as_deref())
            .flatten()
    }
}

/// Bound one SSE wire event, including unfinished data and metadata. A
/// connection-owned GET stream must not spend a lifetime response-body quota.
/// Decode UTF-8 and CR/LF framing in the shared SSE parser as before.
#[derive(Default)]
struct SseEventBudget {
    bytes: usize,
    line_has_bytes: bool,
    previous_cr: bool,
}

impl SseEventBudget {
    fn check(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        for &byte in chunk {
            self.bytes = self.bytes.saturating_add(1);
            if self.bytes > MAX_HTTP_BODY {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "MCP SSE event exceeds the 10 MiB limit",
                ));
            }
            if byte == b'\n' && self.previous_cr {
                self.previous_cr = false;
                continue;
            }
            self.previous_cr = byte == b'\r';
            if matches!(byte, b'\r' | b'\n') {
                if !self.line_has_bytes {
                    self.bytes = 0;
                }
                self.line_has_bytes = false;
            } else {
                self.line_has_bytes = true;
            }
        }
        Ok(())
    }
}

enum HttpSseByteBudget {
    Response(usize),
    ServerEvents(SseEventBudget),
}

struct BoundedHttpSseDecoder {
    parser: crate::sse::SseParser,
    pending_utf8: Vec<u8>,
    budget: HttpSseByteBudget,
}

impl BoundedHttpSseDecoder {
    fn new() -> Self {
        Self {
            parser: crate::sse::SseParser::new(),
            pending_utf8: Vec::new(),
            budget: HttpSseByteBudget::Response(0),
        }
    }

    fn for_server_events() -> Self {
        Self {
            budget: HttpSseByteBudget::ServerEvents(SseEventBudget::default()),
            ..Self::new()
        }
    }

    /// Validate the entire wire chunk before dispatch. Transfer its allocation
    /// directly to the caller when it begins and ends on UTF-8 boundaries.
    fn decode_chunk(&mut self, chunk: Vec<u8>) -> Result<String> {
        match &mut self.budget {
            HttpSseByteBudget::Response(received_bytes) => {
                *received_bytes = received_bytes.checked_add(chunk.len()).ok_or_else(|| {
                    tool_err("MCP_PROTOCOL", "SSE response byte count overflowed")
                })?;
                if *received_bytes > MAX_HTTP_BODY {
                    return Err(tool_err(
                        "MCP_PROTOCOL",
                        format!("SSE response exceeded {MAX_HTTP_BODY} bytes"),
                    ));
                }
            }
            HttpSseByteBudget::ServerEvents(budget) => {
                budget
                    .check(&chunk)
                    .map_err(|error| tool_err("MCP_PROTOCOL", error.to_string()))?;
            }
        }
        let bytes = if self.pending_utf8.is_empty() {
            chunk
        } else {
            let mut bytes = std::mem::take(&mut self.pending_utf8);
            bytes.extend(chunk);
            bytes
        };
        match String::from_utf8(bytes) {
            Ok(text) => Ok(text),
            Err(error) if error.utf8_error().error_len().is_none() => {
                let valid = error.utf8_error().valid_up_to();
                let mut bytes = error.into_bytes();
                self.pending_utf8 = bytes.split_off(valid);
                String::from_utf8(bytes).map_err(|err| {
                    tool_err("MCP_PROTOCOL", format!("invalid SSE UTF-8 prefix: {err}"))
                })
            }
            Err(error) => Err(tool_err(
                "MCP_PROTOCOL",
                format!("SSE response is not valid UTF-8: {error}"),
            )),
        }
    }

    fn retry_interval_ms(&self) -> Option<u64> {
        self.parser.retry_interval_ms()
    }

    fn finish(&mut self) -> Result<Option<crate::sse::SseEvent>> {
        if !self.pending_utf8.is_empty() {
            return Err(tool_err(
                "MCP_PROTOCOL",
                "SSE response ended with invalid UTF-8: incomplete code point",
            ));
        }
        Ok(self.parser.flush())
    }
}

#[derive(Clone, Copy)]
enum HttpRoundTripKind<'a> {
    Request { expected_id: u64, method: &'a str },
    AcceptedMessage { description: &'static str },
}

#[derive(Clone, Copy)]
enum HttpResponseMediaType {
    Json,
    EventStream,
}

enum HttpEventStreamOpen {
    Unsupported,
    SessionExpired,
    Stream(crate::http::client::Response),
}

impl HttpTransport {
    /// # Errors
    ///
    /// Fails when custom headers are malformed, unsafe, duplicated, or claim
    /// a protocol-owned header.
    pub fn new(url: &str, headers: Vec<(String, String)>) -> Result<Self> {
        let headers = super::config::normalize_http_headers(headers).map_err(|reason| {
            tool_err(
                "MCP_CONFIG_INVALID",
                format!("invalid custom HTTP headers: {reason}"),
            )
        })?;
        Ok(Self {
            client: crate::http::client::Client::new(),
            url: url.to_string(),
            headers,
            authentication: None,
            session: Mutex::new(HttpSessionState::default()),
            authentication_failed: AtomicBool::new(false),
            progress: std::sync::Arc::new(ProgressRegistry::default()),
            roots: ClientRoots::default(),
            tools_list_changed_generation: AtomicU64::new(0),
            next_id: AtomicU64::new(1),
            alive: std::sync::atomic::AtomicBool::new(true),
            listener_started: AtomicBool::new(false),
            session_changed: asupersync::sync::Notify::new(),
            abort_notify: asupersync::sync::Notify::new(),
            lane: std::sync::Arc::new(asupersync::sync::Mutex::new(())),
        })
    }

    /// Keep explicit configured headers authoritative. Fallible OAuth header
    /// insertion follows protocol headers, so header limits fail before send.
    pub(crate) fn with_authentication(mut self, binding: super::auth::AuthBinding) -> Result<Self> {
        if self
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        {
            return Err(tool_err(
                "MCP_AUTH_STATIC_HEADER",
                "managed OAuth cannot replace an explicit Authorization header",
            ));
        }
        self.authentication = Some(binding);
        Ok(self)
    }

    async fn current_authorization_header(&self) -> Result<Option<String>> {
        let result = match &self.authentication {
            Some(binding) => binding.authorization_header(true).await,
            None => Ok(None),
        };
        if result
            .as_ref()
            .is_err_and(super::manager::is_authentication_error)
        {
            self.authentication_failed.store(true, Ordering::Release);
        }
        result
    }

    fn check_authentication_status(&self, status: u16) -> Result<()> {
        let result = reject_authentication_status(status);
        if result.is_err() {
            self.authentication_failed.store(true, Ordering::Release);
        }
        result
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn next_request_id(&self) -> Result<u64> {
        self.next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| tool_err("MCP_PROTOCOL", "HTTP request id space exhausted"))
    }

    fn wire_state(&self) -> HttpWireState {
        let session = Self::lock(&self.session);
        HttpWireState {
            generation: session.generation,
            session_id: session.session_id.clone(),
            protocol_version: session.protocol_version.clone(),
        }
    }

    fn session_generation(&self) -> u64 {
        Self::lock(&self.session).generation
    }

    fn session_is_initialized(&self, generation: u64) -> bool {
        let session = Self::lock(&self.session);
        session.generation == generation && session.initialized
    }

    /// An acknowledgement belongs only to the generation whose headers were
    /// sent. A late response cannot make an expired or replacement session
    /// ready, and successful notification framing alone cannot invent one.
    fn mark_session_initialized(&self, generation: u64) {
        let mut session = Self::lock(&self.session);
        if session.generation != generation
            || session.protocol_version.is_none()
            || !self.alive.load(Ordering::SeqCst)
        {
            return;
        }
        session.initialized = true;
        drop(session);
        self.session_changed.notify_waiters();
    }

    async fn wait_for_session_initialization(&self, generation: u64) {
        self.session_changed
            .wait_until(|| {
                let session = Self::lock(&self.session);
                session.generation != generation || session.initialized
            })
            .await;
    }

    fn session_delete_dispatch(&self, wire_state: HttpWireState) -> HttpSessionDeleteDispatch {
        HttpSessionDeleteDispatch {
            client: self.client.clone(),
            url: self.url.clone(),
            headers: self.headers.clone(),
            authentication: self.authentication.clone(),
            wire_state,
        }
    }

    /// Seal the transport and atomically take the latest negotiated session
    /// for orderly DELETE. Session publication uses the same lock, so close
    /// cannot snapshot an older state while a newer initialize commits.
    fn seal_and_take_session(&self) -> HttpWireState {
        let mut session = Self::lock(&self.session);
        self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(updates) = self.roots.updates.get() {
            updates.retire(session.generation);
        }
        let wire_state = HttpWireState {
            generation: session.generation,
            session_id: session.session_id.clone(),
            protocol_version: session.protocol_version.clone(),
        };
        let generation = session.generation.wrapping_add(1);
        *session = HttpSessionState {
            generation,
            ..HttpSessionState::default()
        };
        drop(session);
        self.abort_notify.notify_waiters();
        self.session_changed.notify_waiters();
        wire_state
    }

    /// Retire the transport only if `generation` still names the active
    /// protocol session. Holding the session lock across the terminal state
    /// transition prevents an old GET listener from racing a successful
    /// renewal and aborting the replacement session.
    fn abort_if_session_generation(&self, generation: u64) -> bool {
        let session = Self::lock(&self.session);
        if session.generation != generation || !self.alive.load(std::sync::atomic::Ordering::SeqCst)
        {
            return false;
        }
        self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(updates) = self.roots.updates.get() {
            updates.retire(generation);
        }
        drop(session);
        self.abort_notify.notify_waiters();
        true
    }

    fn cancellation_dispatch(
        &self,
        request_id: u64,
        wire_state: HttpWireState,
    ) -> HttpCancellationDispatch {
        HttpCancellationDispatch {
            client: self.client.clone(),
            url: self.url.clone(),
            headers: self.headers.clone(),
            authentication: self.authentication.clone(),
            wire_state,
            request_id,
            task_id: None,
        }
    }

    fn expire_session_if_current(&self, generation: u64) {
        let mut session = Self::lock(&self.session);
        if session.generation != generation {
            return;
        }
        if let Some(updates) = self.roots.updates.get() {
            updates.retire(generation);
        }
        session.generation = session.generation.wrapping_add(1);
        session.session_id = None;
        session.protocol_version = None;
        session.task_capabilities = TaskCapabilities::default();
        session.initialized = false;
        drop(session);
        self.session_changed.notify_waiters();
    }

    fn reset_session_state(&self) {
        let mut session = Self::lock(&self.session);
        if let Some(updates) = self.roots.updates.get() {
            updates.retire(session.generation);
        }
        let generation = session.generation.wrapping_add(1);
        *session = HttpSessionState {
            generation,
            ..HttpSessionState::default()
        };
        drop(session);
        self.session_changed.notify_waiters();
    }

    fn begin_provisional_session(&self, candidate_session_id: Option<&str>) -> Result<()> {
        let Some(session_id) = candidate_session_id else {
            return Ok(());
        };
        validate_http_session_id(session_id)?;
        let mut session = Self::lock(&self.session);
        if !self.alive.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(tool_err(
                "MCP_TRANSPORT_CLOSED",
                "HTTP transport closed before initialize session publication",
            ));
        }
        if let Some(updates) = self.roots.updates.get() {
            updates.retire(session.generation);
        }
        session.generation = session.generation.wrapping_add(1);
        session.session_id = Some(session_id.to_string());
        session.initialized = false;
        drop(session);
        self.session_changed.notify_waiters();
        Ok(())
    }

    /// Admit only the first public initialize call. A failed initialize may
    /// leave a server-assigned provisional session for `close()` to retire;
    /// rejecting retries without mutation preserves that cleanup ownership.
    // Guard scope is deliberate; tightening drops would change lock-hold semantics.
    #[allow(clippy::significant_drop_tightening)]
    fn ensure_explicit_initialize_admissible(&self) -> Result<()> {
        let session = Self::lock(&self.session);
        if !self.alive.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(tool_err(
                "MCP_TRANSPORT_CLOSED",
                "cannot initialize a closed HTTP transport",
            ));
        }
        if session.session_id.is_some()
            || session.protocol_version.is_some()
            || session.initialize_params.is_some()
        {
            return Err(tool_err(
                "MCP_PROTOCOL",
                "HTTP transport is already initialized or has an initialize in progress",
            ));
        }
        Ok(())
    }

    async fn run_until_abort<F, T>(&self, operation: F) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        if !self.alive.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(tool_err(
                "MCP_TRANSPORT_UNAVAILABLE",
                "HTTP transport was aborted before request dispatch",
            ));
        }
        let operation = operation.fuse();
        let aborted = self
            .abort_notify
            .wait_until(|| !self.alive.load(std::sync::atomic::Ordering::SeqCst))
            .fuse();
        futures::pin_mut!(operation, aborted);
        match futures::future::select(operation, aborted).await {
            futures::future::Either::Left((result, _)) => {
                // The operation and abort wakeup can become ready together.
                // Treat the result as linearized before close only when the
                // terminal flag still says the transport is live.
                if self.alive.load(std::sync::atomic::Ordering::SeqCst) {
                    result
                } else {
                    Err(tool_err(
                        "MCP_TRANSPORT_CLOSED",
                        "HTTP transport was aborted during an in-flight request",
                    ))
                }
            }
            futures::future::Either::Right(((), _)) => Err(tool_err(
                "MCP_TRANSPORT_CLOSED",
                "HTTP transport was aborted during an in-flight request",
            )),
        }
    }

    async fn run_until_session_change<F, T>(
        &self,
        generation: u64,
        operation: F,
    ) -> Result<Option<T>>
    where
        F: Future<Output = Result<T>>,
    {
        if self.session_generation() != generation {
            return Ok(None);
        }
        let operation = operation.fuse();
        let changed = self
            .session_changed
            .wait_until(|| self.session_generation() != generation)
            .fuse();
        futures::pin_mut!(operation, changed);
        match futures::future::select(operation, changed).await {
            futures::future::Either::Left((result, _)) => {
                // Both futures can become ready in the same scheduling turn.
                // In that tie the left-biased select may return an error from
                // the old stream, so re-check before exposing its result.
                if self.session_generation() == generation {
                    result.map(Some)
                } else {
                    Ok(None)
                }
            }
            futures::future::Either::Right(((), _)) => Ok(None),
        }
    }

    async fn run_with_deadline<F, T>(
        operation: F,
        timeout: Duration,
        description: &'static str,
    ) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        let now = asupersync::Cx::current()
            .and_then(|cx| cx.timer_driver())
            .map_or_else(asupersync::time::wall_now, |timer| timer.now());
        let operation = operation.fuse();
        let deadline = asupersync::time::sleep(now, timeout).fuse();
        futures::pin_mut!(operation, deadline);
        match futures::future::select(operation, deadline).await {
            futures::future::Either::Left((result, _)) => result,
            futures::future::Either::Right(((), _)) => Err(tool_err(
                "MCP_TRANSPORT_IO",
                format!("{description} exceeded the absolute {timeout:?} deadline"),
            )),
        }
    }

    /// One POST round-trip, returning a validated JSON-RPC response value.
    #[cfg(test)]
    async fn round_trip(
        &self,
        frame: &Value,
        timeout: Duration,
        kind: HttpRoundTripKind<'_>,
    ) -> Result<Value> {
        self.round_trip_with_wire_state(frame, timeout, kind, None)
            .await
    }

    async fn round_trip_with_wire_state(
        &self,
        frame: &Value,
        timeout: Duration,
        kind: HttpRoundTripKind<'_>,
        wire_state: Option<&HttpWireState>,
    ) -> Result<Value> {
        // Boxed: clippy::large_futures.
        Box::pin(self.run_until_abort(Self::run_with_deadline(
            self.round_trip_inner(frame, timeout, kind, wire_state),
            timeout,
            "HTTP JSON-RPC round trip",
        )))
        .await
    }

    #[allow(clippy::too_many_lines)]
    async fn round_trip_inner(
        &self,
        frame: &Value,
        timeout: Duration,
        kind: HttpRoundTripKind<'_>,
        wire_state_override: Option<&HttpWireState>,
    ) -> Result<Value> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| tool_err("MCP_TRANSPORT_IO", "HTTP request deadline is out of range"))?;
        let mut request = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        for (name, value) in &self.headers {
            // ubs:ignore names and values validated at HttpTransport::new
            request = request.header(name.clone(), value.clone());
        }
        let wire_state = wire_state_override
            .cloned()
            .unwrap_or_else(|| self.wire_state());
        let had_assigned_session = wire_state.session_id.is_some();
        if let Some(session) = wire_state.session_id.as_deref() {
            // ubs:ignore CR/LF-filtered at capture (hostile-server guard above)
            request = request.header("Mcp-Session-Id", session.to_string());
        }
        if let Some(protocol_version) = wire_state.protocol_version.as_deref() {
            // ubs:ignore validated at initialize-state capture below
            request = request.header("Mcp-Protocol-Version", protocol_version.to_string());
        }
        if let Some(value) = self.current_authorization_header().await? {
            request = request.try_header("Authorization", value)?;
        }
        let response = request
            .json(frame)
            .map_err(|err| tool_err("MCP_TRANSPORT_IO", format!("encode: {err}")))?
            .timeout(timeout)
            .send()
            .await
            .map_err(|err| tool_err("MCP_TRANSPORT_IO", format!("send: {err}")))?;

        let status = response.status();
        // Authentication rejection is definitive. Do not read an untrusted
        // error body, replay the request, or spend a server-crash retry.
        self.check_authentication_status(status)?;
        let candidate_session_id = response
            .headers()
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("mcp-session-id"))
            .map(|(_, value)| value.clone());
        let content_type = response
            .headers()
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        if status == 404 && had_assigned_session {
            self.expire_session_if_current(wire_state.generation);
            return Err(tool_err(
                "MCP_SESSION_EXPIRED",
                "server rejected the active Mcp-Session-Id with HTTP 404",
            ));
        }
        if !(200..300).contains(&status) {
            let body = response.text_limited(4096).await.unwrap_or_default();
            // This text reaches `/mcp` health and model-visible tool errors:
            // name only the origin (the URL's userinfo, path, and query can
            // hold credentials) and bound and escape the server-chosen body.
            let body: String = body
                .trim()
                .chars()
                .take(MAX_HTTP_ERROR_BODY_CHARS)
                .collect();
            return Err(tool_err(
                "MCP_HTTP_STATUS",
                format!(
                    "HTTP {status} from {}: {}",
                    redacted_origin(&self.url),
                    super::config::display_safe(&body)
                ),
            ));
        }
        let initialize_session_id = match kind {
            HttpRoundTripKind::Request {
                method: "initialize",
                ..
            } => candidate_session_id.as_deref(),
            _ => None,
        };
        if let Some(session_id) = initialize_session_id {
            validate_http_session_id(session_id)?;
        }
        if matches!(
            kind,
            HttpRoundTripKind::Request {
                method: "initialize",
                ..
            }
        ) && let Err(error) = self.begin_provisional_session(initialize_session_id)
        {
            // A close that won before the response headers were processed
            // could not have observed this server-created session. If the
            // response future is still being polled, retire that late session
            // before returning the terminal error.
            if is_transport_closed(&error)
                && let Some(session_id) = initialize_session_id
            {
                let _ = self
                    .send_session_delete(HttpWireState {
                        generation: self.session_generation(),
                        session_id: Some(session_id.to_string()),
                        protocol_version: Some(MCP_PROTOCOL_VERSION.to_string()),
                    })
                    .await;
            }
            return Err(error);
        }
        match kind {
            HttpRoundTripKind::AcceptedMessage { .. } if status == 202 => {
                let body = response.bytes_limited(1).await.map_err(|err| {
                    tool_err(
                        "MCP_PROTOCOL",
                        format!("HTTP 202 response body was not empty: {err}"),
                    )
                })?;
                if body.is_empty() {
                    return Ok(Value::Null);
                }
                return Err(tool_err(
                    "MCP_PROTOCOL",
                    "HTTP 202 response to a JSON-RPC notification or response must have no body",
                ));
            }
            HttpRoundTripKind::AcceptedMessage { description } => {
                return Err(tool_err(
                    "MCP_PROTOCOL",
                    format!("HTTP {description} expected status 202, received {status}"),
                ));
            }
            HttpRoundTripKind::Request { method, .. } if status == 202 => {
                return Err(tool_err(
                    "MCP_PROTOCOL",
                    format!("HTTP 202 cannot acknowledge JSON-RPC request {method:?}"),
                ));
            }
            HttpRoundTripKind::Request { .. } => {}
        }

        let HttpRoundTripKind::Request {
            expected_id,
            method,
        } = kind
        else {
            unreachable!("notification status handling returned above");
        };
        let media_type = classify_http_response_media_type(&content_type)?;
        let response_wire_state = if method == "initialize" {
            self.wire_state()
        } else {
            wire_state
        };
        let result = match media_type {
            HttpResponseMediaType::EventStream => {
                self.receive_sse_response(response, expected_id, deadline, &response_wire_state)
                    .await
            }
            HttpResponseMediaType::Json => match response.text_limited(MAX_HTTP_BODY).await {
                Ok(body) => serde_json::from_str::<Value>(&body)
                    .map_err(|err| {
                        tool_err(
                            "MCP_PROTOCOL",
                            format!("response is not JSON: {err} (body: {:.200})", body.trim()),
                        )
                    })
                    .and_then(|value| validate_jsonrpc_response(&value, expected_id)),
                Err(error) => Err(tool_err("MCP_TRANSPORT_IO", format!("read body: {error}"))),
            },
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => return Err(error),
        };

        if method == "initialize" {
            self.capture_initialize_state(&result, candidate_session_id.clone(), frame)?;
        }
        Ok(result)
    }

    fn capture_initialize_state(
        &self,
        result: &Value,
        candidate_session_id: Option<String>,
        initialize_frame: &Value,
    ) -> Result<()> {
        let protocol_version = validate_initialize_result(result)?;
        let task_capabilities = TaskCapabilities::from_initialize(result)?;
        let context_capabilities = super::updates::UpdateCapabilities::from_initialize(result)?;
        if let Some(session_id) = candidate_session_id.as_deref() {
            validate_http_session_id(session_id)?;
        }
        let mut session = Self::lock(&self.session);
        if !self.alive.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(tool_err(
                "MCP_TRANSPORT_CLOSED",
                "HTTP transport closed before initialize state publication",
            ));
        }
        let generation = session.generation.wrapping_add(1);
        if let Some(updates) = self.roots.updates.get() {
            updates.initialize(generation, context_capabilities)?;
        }
        *session = HttpSessionState {
            generation,
            session_id: candidate_session_id,
            protocol_version: Some(protocol_version.to_string()),
            initialize_params: Some(
                initialize_frame
                    .get("params")
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
            task_capabilities,
            initialized: false,
        };
        drop(session);
        self.session_changed.notify_waiters();
        Ok(())
    }

    async fn request_once(&self, method: &str, params: &Value, timeout: Duration) -> Result<Value> {
        self.request_once_with_wire_state(method, params, timeout, &self.wire_state())
            .await
    }

    async fn request_once_with_wire_state(
        &self,
        method: &str,
        params: &Value,
        timeout: Duration,
        wire_state: &HttpWireState,
    ) -> Result<Value> {
        validate_outgoing_params(method, params)?;
        let id = self.next_request_id()?;
        let mut frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        });
        if !params.is_null() {
            frame["params"] = params.clone();
        }
        let cancellation = request_allows_cancellation_notification(method, params)
            .then(|| self.cancellation_dispatch(id, wire_state.clone()));
        let mut pending_request = PendingHttpRequest {
            transport: self,
            cancellation,
            runtime: asupersync::runtime::Runtime::current_handle(),
            armed: true,
        };
        let result = self
            .round_trip_with_wire_state(
                &frame,
                timeout,
                HttpRoundTripKind::Request {
                    expected_id: id,
                    method,
                },
                Some(wire_state),
            )
            .await;
        match &result {
            Ok(_) => pending_request.disarm(),
            Err(error) if is_session_expired(error) || is_server_error(error) => {
                pending_request.disarm();
            }
            Err(error) if is_transport_io(error) || is_delivery_indeterminate(error) => {
                pending_request.cancel_and_abort().await;
            }
            Err(_) => {
                // A malformed or mismatched response proves the request was
                // accepted but leaves its outcome unknowable. Never reuse
                // that logical HTTP session for another side effect.
                self.abort();
                pending_request.disarm();
            }
        }
        result
    }

    async fn notify_once(&self, method: &str, params: &Value) -> Result<()> {
        validate_outgoing_params(method, params)?;
        let mut frame = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if !params.is_null() {
            frame["params"] = params.clone();
        }
        let wire_state = self.wire_state();
        let mut pending_notification = PendingHttpRequest {
            transport: self,
            cancellation: None,
            runtime: None,
            armed: true,
        };
        let result = self
            .round_trip_with_wire_state(
                &frame,
                DEFAULT_MCP_TIMEOUT,
                HttpRoundTripKind::AcceptedMessage {
                    description: "JSON-RPC notification",
                },
                Some(&wire_state),
            )
            .await
            .map(|_| {
                if method == "notifications/initialized" {
                    self.mark_session_initialized(wire_state.generation);
                }
            });
        pending_notification.disarm();
        if let Err(error) = &result
            && !is_session_expired(error)
            && !is_server_error(error)
        {
            // The notification's delivery or framing is ambiguous. Retiring
            // the connection is safer than sending later side effects on a
            // stream whose protocol state may already have advanced.
            self.abort();
        }
        result
    }

    async fn send_server_response(&self, frame: &Value, wire_state: &HttpWireState) -> Result<()> {
        // Box the nested POST edge: an SSE response can contain a server
        // request, whose client response is another HTTP round-trip.
        let result = Box::pin(self.round_trip_with_wire_state(
            frame,
            DEFAULT_MCP_TIMEOUT,
            HttpRoundTripKind::AcceptedMessage {
                description: "JSON-RPC response",
            },
            Some(wire_state),
        ))
        .await;
        match result {
            Err(error)
                if is_session_expired(&error)
                    || super::manager::is_authentication_error(&error) =>
            {
                Err(tool_err(
                    "MCP_DELIVERY_INDETERMINATE",
                    "server rejected the client response inside an already-accepted SSE request; the original request may have completed and was not replayed",
                ))
            }
            result => result.map(|_| ()),
        }
    }

    async fn open_event_stream(
        &self,
        wire_state: &HttpWireState,
        last_event_id: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<HttpEventStreamOpen> {
        let had_session = wire_state.session_id.is_some();
        let mut request = self
            .client
            .get(&self.url)
            .header("Accept", "text/event-stream");
        for (name, value) in &self.headers {
            request = request.header(name.clone(), value.clone());
        }
        if let Some(session_id) = wire_state.session_id.as_deref() {
            request = request.header("Mcp-Session-Id", session_id.to_string());
        }
        if let Some(protocol_version) = wire_state.protocol_version.as_deref() {
            request = request.header("Mcp-Protocol-Version", protocol_version.to_string());
        }
        if let Some(last_event_id) = last_event_id {
            super::config::validate_http_header_value(last_event_id).map_err(|err| {
                tool_err(
                    "MCP_PROTOCOL",
                    format!("invalid Last-Event-ID resume cursor: {err}"),
                )
            })?;
            request = request.header("Last-Event-ID", last_event_id.to_string());
        }
        let header_timeout = timeout.unwrap_or(DEFAULT_MCP_TIMEOUT);
        Self::run_with_deadline(
            async move {
                // Include refresh in the GET's existing deadline, including
                // event-stream reconnection and resume requests.
                if let Some(value) = self.current_authorization_header().await? {
                    request = request.try_header("Authorization", value)?;
                }
                let response = request.no_timeout().send().await.map_err(|err| {
                    // Preserve initial activation's error classification.
                    // Only identified continuations gain transport retries.
                    let code = if last_event_id.is_none()
                        || is_retryable_http_continuation_error(&err)
                    {
                        "MCP_TRANSPORT_IO"
                    } else {
                        "MCP_HTTP_STREAM_OPEN"
                    };
                    tool_err(code, format!("open server event stream: {err}"))
                })?;
                let status = response.status();
                self.check_authentication_status(status)?;
                if status == 405 {
                    // GET is optional. Do not let a hostile or broken server
                    // hold activation open by drip-feeding an ignored body.
                    return Ok(HttpEventStreamOpen::Unsupported);
                }
                if status == 404 && had_session {
                    // The status is sufficient to classify expiry; dropping
                    // the body makes fail-close independent of body progress.
                    return Ok(HttpEventStreamOpen::SessionExpired);
                }
                if status != 200 {
                    // The server-initiated stream is optional. A server that
                    // answers the GET with anything but a stream (202, 404
                    // without a session, 4xx/5xx) simply does not offer one at
                    // this endpoint; treating that as fatal retired the whole
                    // transport, including a working POST channel, so the next
                    // request or notification failed with
                    // "HTTP transport was aborted before request dispatch".
                    let body = response.text_limited(4096).await.unwrap_or_default();
                    tracing::warn!(
                        status,
                        body = %body.trim(),
                        "MCP HTTP server event stream not offered; continuing without it"
                    );
                    return Ok(HttpEventStreamOpen::Unsupported);
                }
                let content_type = response
                    .headers()
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                    .map(|(_, value)| value.as_str())
                    .unwrap_or_default();
                if !content_type
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("text/event-stream")
                {
                    tracing::warn!(
                        content_type,
                        "MCP HTTP GET answered without text/event-stream; continuing without a server event stream"
                    );
                    return Ok(HttpEventStreamOpen::Unsupported);
                }
                Ok(HttpEventStreamOpen::Stream(response))
            },
            header_timeout,
            "HTTP server-event stream establishment",
        )
        .await
    }

    async fn send_session_delete(&self, wire_state: HttpWireState) -> Result<()> {
        self.send_session_delete_with_timeout(wire_state, HTTP_CLOSE_TIMEOUT)
            .await
    }

    async fn send_session_delete_with_timeout(
        &self,
        wire_state: HttpWireState,
        timeout: Duration,
    ) -> Result<()> {
        self.session_delete_dispatch(wire_state).send(timeout).await
    }

    async fn handle_sse_message(
        &self,
        value: Value,
        expected_id: u64,
        wire_state: &HttpWireState,
    ) -> Result<Option<Value>> {
        let object = value
            .as_object()
            .ok_or_else(|| tool_err("MCP_PROTOCOL", "SSE JSON-RPC message must be an object"))?;
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(tool_err(
                "MCP_PROTOCOL",
                "SSE JSON-RPC message must declare jsonrpc \"2.0\"",
            ));
        }
        if let Some(method) = object.get("method") {
            if object.contains_key("result") || object.contains_key("error") {
                return Err(tool_err(
                    "MCP_PROTOCOL",
                    "SSE JSON-RPC request or notification must not contain result or error",
                ));
            }
            let method = method
                .as_str()
                .ok_or_else(|| tool_err("MCP_PROTOCOL", "SSE JSON-RPC method must be a string"))?;
            if object
                .get("params")
                .is_some_and(|params| !params.is_object())
            {
                return Err(tool_err(
                    "MCP_PROTOCOL",
                    "SSE JSON-RPC request or notification params must be an object",
                ));
            }
            let Some(id) = object.get("id") else {
                // Both POST SSE and the optional GET stream reach this path.
                // Match the receiving stream's generation, not the latest
                // session: an old stream must not address a new subscription.
                if let Some(updates) = self.roots.updates.get() {
                    updates.publish(&value, wire_state.generation);
                }
                if method == "notifications/progress" {
                    self.progress.publish(&value, wire_state.generation);
                } else if method == "notifications/cancelled" {
                    self.roots
                        .elicitation
                        .cancel(object.get("params"), wire_state.generation);
                } else if method == "notifications/tools/list_changed" {
                    self.tools_list_changed_generation
                        .store(wire_state.generation.wrapping_add(1), Ordering::Release);
                }
                return Ok(None);
            };
            if !matches!(id, Value::Number(_) | Value::String(_)) {
                return Err(tool_err(
                    "MCP_PROTOCOL",
                    "SSE JSON-RPC request id must be a string or number",
                ));
            }
            if let Some(response) =
                self.roots
                    .route(method, id, object.get("params"), wire_state.generation)
            {
                self.send_server_response(&response, wire_state).await?;
            }
            return Ok(None);
        }
        validate_jsonrpc_response(&value, expected_id).map(Some)
    }

    async fn handle_sse_event(
        &self,
        event: crate::sse::SseEvent,
        expected_id: u64,
        wire_state: &HttpWireState,
    ) -> Result<Option<Value>> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(data).map_err(|err| {
            tool_err(
                "MCP_PROTOCOL",
                format!("SSE event data is not a JSON-RPC message: {err}"),
            )
        })?;
        self.handle_sse_message(value, expected_id, wire_state)
            .await
    }

    async fn handle_server_stream_event(
        &self,
        event: crate::sse::SseEvent,
        wire_state: &HttpWireState,
    ) -> Result<()> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(());
        }
        let value: Value = serde_json::from_str(data).map_err(|err| {
            tool_err(
                "MCP_PROTOCOL",
                format!("server-stream SSE data is not a JSON-RPC message: {err}"),
            )
        })?;
        if value.get("method").is_none() {
            return Err(tool_err(
                "MCP_PROTOCOL",
                "unsolicited HTTP GET stream must not contain a JSON-RPC response",
            ));
        }
        let unexpected_response = self.handle_sse_message(value, 0, wire_state).await?;
        debug_assert!(unexpected_response.is_none());
        Ok(())
    }

    async fn receive_request_sse_stream(
        &self,
        response: crate::http::client::Response,
        expected_id: u64,
        cursor: &mut HttpSseCursor,
        wire_state: &HttpWireState,
    ) -> Result<Option<Value>> {
        let mut stream = response.bytes_stream();
        let mut decoder = BoundedHttpSseDecoder::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| http_sse_read_error(error, "read SSE body"))?;
            // Reopening HTTP must not reset a logical request's body quota.
            cursor.charge_response_bytes(chunk.len())?;
            let text = decoder.decode_chunk(chunk)?;
            for event in decoder.parser.events(&text) {
                if !cursor.accept(&event)? {
                    continue;
                }
                if let Some(result) = self
                    .handle_sse_event(event, expected_id, wire_state)
                    .await?
                {
                    return Ok(Some(result));
                }
            }
            // A retry-only control frame does not dispatch an SSE event.
            cursor.observe_retry(decoder.retry_interval_ms());
        }
        if let Some(event) = decoder.finish()?
            && cursor.accept(&event)?
            && let Some(result) = self
                .handle_sse_event(event, expected_id, wire_state)
                .await?
        {
            return Ok(Some(result));
        }
        cursor.observe_retry(decoder.retry_interval_ms());
        Ok(None)
    }

    async fn wait_for_sse_resume(
        &self,
        cursor: &HttpSseCursor,
        wire_state: &HttpWireState,
        deadline: Option<Instant>,
    ) -> Result<()> {
        let wait = async {
            let mut remaining = cursor.reconnect_delay();
            while !remaining.is_zero() {
                let mut delay = remaining.min(HTTP_SSE_RETRY_SLICE);
                if let Some(deadline) = deadline {
                    let budget = deadline.saturating_duration_since(Instant::now());
                    if budget.is_zero() {
                        return Err(tool_err(
                            "MCP_DELIVERY_INDETERMINATE",
                            "SSE request deadline expired while waiting to resume; the original request was not replayed",
                        ));
                    }
                    delay = delay.min(budget);
                }
                let now = asupersync::Cx::current()
                    .and_then(|cx| cx.timer_driver())
                    .map_or_else(asupersync::time::wall_now, |timer| timer.now());
                asupersync::time::sleep(now, delay).await;
                remaining = remaining.saturating_sub(delay);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(tool_err(
                    "MCP_DELIVERY_INDETERMINATE",
                    "SSE request deadline expired before resumption; the original request was not replayed",
                ));
            }
            Ok(())
        };
        self.run_until_abort(self.run_until_session_change(wire_state.generation, wait))
            .await?
            .ok_or_else(|| {
                tool_err(
                    "MCP_DELIVERY_INDETERMINATE",
                    "protocol session changed while waiting to resume SSE; the original request was not replayed",
                )
            })
    }

    /// Continue only an identified logical stream. A failed GET establishes
    /// no new checkpoint, so retry it with the same session and event id.
    async fn resume_event_stream(
        &self,
        cursor: &HttpSseCursor,
        wire_state: &HttpWireState,
        deadline: Option<Instant>,
    ) -> Result<HttpEventStreamOpen> {
        let last_event_id = cursor.resume_id().ok_or_else(|| {
            tool_err(
                "MCP_DELIVERY_INDETERMINATE",
                "cannot resume SSE without a safe event checkpoint",
            )
        })?;
        loop {
            self.wait_for_sse_resume(cursor, wire_state, deadline)
                .await?;
            let remaining = deadline
                .map(|deadline| {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        Err(tool_err(
                            "MCP_DELIVERY_INDETERMINATE",
                            "SSE request deadline expired before resumption; the original request was not replayed",
                        ))
                    } else {
                        Ok(remaining)
                    }
                })
                .transpose()?;
            let opened = self
                .run_until_abort(self.run_until_session_change(
                    wire_state.generation,
                    self.open_event_stream(wire_state, Some(last_event_id), remaining),
                ))
                .await;
            match opened {
                Ok(Some(opened)) => return Ok(opened),
                Ok(None) => {
                    return Err(tool_err(
                        "MCP_DELIVERY_INDETERMINATE",
                        "protocol session changed while establishing SSE continuation; the original request was not replayed",
                    ));
                }
                // Only transport failures qualify. Authentication, malformed
                // responses, session expiry, and Unsupported stay terminal.
                Err(error) if is_transport_io(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }

    async fn receive_sse_response(
        &self,
        mut response: crate::http::client::Response,
        expected_id: u64,
        deadline: Instant,
        wire_state: &HttpWireState,
    ) -> Result<Value> {
        let mut cursor = HttpSseCursor::default();
        loop {
            match self
                .receive_request_sse_stream(response, expected_id, &mut cursor, wire_state)
                .await
            {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => {}
                Err(error) if is_transport_io(&error) && cursor.resume_id().is_some() => {}
                Err(error) => return Err(error),
            }
            if cursor.resume_id().is_none() {
                return Err(tool_err(
                    "MCP_DELIVERY_INDETERMINATE",
                    "SSE request stream ended before its JSON-RPC response and supplied no resumable event id",
                ));
            }
            response = match self
                .resume_event_stream(&cursor, wire_state, Some(deadline))
                .await
                .map_err(|error| {
                    if super::manager::is_authentication_error(&error) {
                        tool_err(
                            "MCP_DELIVERY_INDETERMINATE",
                            "authentication failed while resuming an already-accepted SSE request; the original request may have completed and was not replayed",
                        )
                    } else {
                        error
                    }
                })?
            {
                HttpEventStreamOpen::Stream(response) => response,
                HttpEventStreamOpen::Unsupported => {
                    return Err(tool_err(
                        "MCP_DELIVERY_INDETERMINATE",
                        "SSE request stream ended before its response and the server rejected resumption",
                    ));
                }
                HttpEventStreamOpen::SessionExpired => {
                    return Err(tool_err(
                        "MCP_DELIVERY_INDETERMINATE",
                        "HTTP session expired after the server accepted a request; refusing to replay it in a new session",
                    ));
                }
            };
        }
    }

    async fn receive_server_event_stream(
        &self,
        response: crate::http::client::Response,
        cursor: &mut HttpSseCursor,
        wire_state: &HttpWireState,
    ) -> Result<()> {
        let mut stream = response.bytes_stream();
        let mut decoder = BoundedHttpSseDecoder::for_server_events();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|error| http_sse_read_error(error, "read server event stream"))?;
            let text = decoder.decode_chunk(chunk)?;
            for event in decoder.parser.events(&text) {
                if cursor.accept(&event)? {
                    self.handle_server_stream_event(event, wire_state).await?;
                }
            }
            cursor.observe_retry(decoder.retry_interval_ms());
        }
        if let Some(event) = decoder.finish()?
            && cursor.accept(&event)?
        {
            self.handle_server_stream_event(event, wire_state).await?;
        }
        cursor.observe_retry(decoder.retry_interval_ms());
        Ok(())
    }

    async fn run_server_event_listener(
        &self,
        wire_state: &HttpWireState,
        mut response: crate::http::client::Response,
    ) -> Result<()> {
        let mut cursor = HttpSseCursor::default();
        loop {
            let result = self
                .receive_server_event_stream(response, &mut cursor, wire_state)
                .await;
            if let Err(error) = result
                && (!is_transport_io(&error) || cursor.resume_id().is_none())
            {
                return Err(error);
            }
            if cursor.resume_id().is_none() {
                return Ok(());
            }
            response = match self.resume_event_stream(&cursor, wire_state, None).await? {
                HttpEventStreamOpen::Unsupported => return Ok(()),
                HttpEventStreamOpen::SessionExpired => {
                    return Err(tool_err(
                        "MCP_SESSION_EXPIRED",
                        "server rejected the active GET stream session during resumption",
                    ));
                }
                HttpEventStreamOpen::Stream(response) => response,
            };
        }
    }

    async fn run_server_event_supervisor(
        &self,
        mut wire_state: HttpWireState,
        mut next_stream: Option<crate::http::client::Response>,
    ) -> Result<()> {
        if next_stream.is_none() {
            // GET support belongs to this negotiated session, not the
            // transport's entire lifetime. Remain dormant after a decline,
            // then try once again when a replacement handshake is ready.
            let _ = self
                .run_until_session_change(
                    wire_state.generation,
                    futures::future::pending::<Result<()>>(),
                )
                .await?;
        }
        loop {
            if let Some(stream) = next_stream.take() {
                let listener_result = self
                    .run_until_session_change(
                        wire_state.generation,
                        self.run_server_event_listener(&wire_state, stream),
                    )
                    .await;
                let listener_result = match listener_result {
                    Ok(result) => result,
                    Err(error) => {
                        if self.abort_if_session_generation(wire_state.generation) {
                            tracing::warn!(error = %error, "MCP HTTP server-event listener failed");
                            return Err(error);
                        }
                        // A newer session won the race with the old listener
                        // failure. Its terminal state belongs only to the old
                        // generation, so continue with the replacement.
                        continue;
                    }
                };
                if listener_result == Some(()) {
                    // No safe checkpoint remained or the server declined
                    // continuation. Wait for a newly initialized session
                    // to supply a fresh, cursor-free stream.
                    let _ = self
                        .run_until_session_change(
                            wire_state.generation,
                            futures::future::pending::<Result<()>>(),
                        )
                        .await?;
                }
            }

            wire_state = self.wire_state();
            if !self.session_is_initialized(wire_state.generation) {
                // capture_initialize_state publishes the negotiated metadata
                // before renewal sends notifications/initialized. Readiness
                // changes without another generation bump, so waiting only
                // for a generation change would strand this supervisor.
                self.wait_for_session_initialization(wire_state.generation)
                    .await;
                continue;
            }

            let opened = self
                .run_until_session_change(
                    wire_state.generation,
                    self.open_event_stream(&wire_state, None, None),
                )
                .await;
            let opened = match opened {
                Ok(opened) => opened,
                Err(error) => {
                    if self.abort_if_session_generation(wire_state.generation) {
                        tracing::warn!(error = %error, "MCP HTTP server-event listener failed");
                        return Err(error);
                    }
                    continue;
                }
            };
            let Some(opened) = opened else {
                continue;
            };
            match opened {
                HttpEventStreamOpen::Stream(stream) => next_stream = Some(stream),
                HttpEventStreamOpen::Unsupported => {
                    let _ = self
                        .run_until_session_change(
                            wire_state.generation,
                            futures::future::pending::<Result<()>>(),
                        )
                        .await?;
                }
                HttpEventStreamOpen::SessionExpired => {
                    let error = tool_err(
                        "MCP_SESSION_EXPIRED",
                        "server rejected the active GET stream session with HTTP 404",
                    );
                    if self.abort_if_session_generation(wire_state.generation) {
                        tracing::warn!(error = %error, "MCP HTTP server-event listener failed");
                        return Err(error);
                    }
                }
            }
        }
    }

    async fn renew_session(&self) -> Result<()> {
        let initialize_params = Self::lock(&self.session)
            .initialize_params
            .clone()
            .ok_or_else(|| {
                tool_err(
                    "MCP_SESSION_EXPIRED",
                    "cannot renew an HTTP session without a validated initialize request",
                )
            })?;
        self.reset_session_state();
        let result = match self
            .request_once("initialize", &initialize_params, DEFAULT_MCP_TIMEOUT)
            .await
        {
            Ok(_) => {
                self.notify_once("notifications/initialized", &serde_json::json!({}))
                    .await
            }
            Err(error) => Err(error),
        };
        if result.is_err() {
            self.abort();
        }
        result
    }
}

fn classify_http_response_media_type(content_type: &str) -> Result<HttpResponseMediaType> {
    let media_type = content_type.split(';').next().unwrap_or_default().trim();
    if media_type.eq_ignore_ascii_case("application/json") {
        Ok(HttpResponseMediaType::Json)
    } else if media_type.eq_ignore_ascii_case("text/event-stream") {
        Ok(HttpResponseMediaType::EventStream)
    } else {
        Err(tool_err(
            "MCP_PROTOCOL",
            format!(
                "HTTP JSON-RPC request response requires Content-Type application/json or text/event-stream, received {content_type:?}"
            ),
        ))
    }
}

fn reject_authentication_status(status: u16) -> Result<()> {
    if matches!(status, 401 | 403) {
        Err(tool_err(
            "MCP_AUTH_REQUIRED",
            format!(
                "HTTP {status}: the MCP server rejected authorization; use /mcp reauth for managed OAuth or update its configured Authorization header"
            ),
        ))
    } else {
        Ok(())
    }
}

fn is_session_expired(error: &Error) -> bool {
    matches!(
        error,
        Error::Tool { tool, message }
            if tool == "mcp" && message.starts_with("[MCP_SESSION_EXPIRED]")
    )
}

fn is_delivery_indeterminate(error: &Error) -> bool {
    matches!(
        error,
        Error::Tool { tool, message }
            if tool == "mcp" && message.starts_with("[MCP_DELIVERY_INDETERMINATE]")
    )
}

/// Server-controlled error bodies are diagnostics, not payloads.
const MAX_HTTP_ERROR_BODY_CHARS: usize = 512;

/// `scheme://host[:port]` of an endpoint, for text that leaves the transport.
fn redacted_origin(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url) else {
        return "<unparseable url>".to_string();
    };
    let host = parsed.host_str().unwrap_or("<no host>");
    parsed.port().map_or_else(
        || format!("{}://{host}", parsed.scheme()),
        |port| format!("{}://{host}:{port}", parsed.scheme()),
    )
}

/// Reopening an identified SSE stream never replays its original POST.
/// Decide from typed errors before the HTTP layer's message is flattened.
fn is_retryable_http_continuation_error(error: &Error) -> bool {
    match error {
        Error::Io(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::InvalidData
                    | std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            false
        }
        // A previously live server can stop accepting briefly during restart.
        Error::Io(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => true,
        // The native HTTP reader uses this exact marker for pre-header EOF.
        // Other Api strings include malformed HTTP and permanent TLS failures.
        Error::Api(message) => {
            message == "HTTP connection closed before headers (transient connection drop)"
        }
        _ => error.is_transient(),
    }
}

/// Malformed HTTP chunk framing is not a dropped SSE connection. Preserve the
/// native I/O cause before flattening it so a safe checkpoint cannot turn a
/// protocol failure into an endless continuation loop.
fn http_sse_read_error(error: std::io::Error, description: &str) -> Error {
    // The native body-idle timer predates typed timeout errors. Its exact,
    // host-owned marker remains recoverable; arbitrary Other errors do not.
    let idle_timeout = error.kind() == std::io::ErrorKind::Other
        && error.to_string() == "Request timed out reading body stream";
    let error = Error::from(error);
    let code = if idle_timeout || is_retryable_http_continuation_error(&error) {
        "MCP_TRANSPORT_IO"
    } else {
        "MCP_PROTOCOL"
    };
    tool_err(code, format!("{description}: {error}"))
}

fn is_transport_io(error: &Error) -> bool {
    matches!(
        error,
        Error::Tool { tool, message }
            if tool == "mcp" && message.starts_with("[MCP_TRANSPORT_IO]")
    )
}

fn is_transport_closed(error: &Error) -> bool {
    matches!(
        error,
        Error::Tool { tool, message }
            if tool == "mcp" && message.starts_with("[MCP_TRANSPORT_CLOSED]")
    )
}

fn is_server_error(error: &Error) -> bool {
    matches!(
        error,
        Error::Tool { tool, message }
            if tool == "mcp" && message.starts_with("[MCP_SERVER_ERROR]")
    )
}

fn validate_outgoing_params(method: &str, params: &Value) -> Result<()> {
    if params.is_null() || params.is_object() {
        Ok(())
    } else {
        Err(tool_err(
            "MCP_PROTOCOL",
            format!("JSON-RPC method {method:?} requires object-valued params"),
        ))
    }
}

/// Task creation has its own cancellation protocol, including before its
/// acknowledgement arrives. A request-id cancellation cannot identify that
/// durable work. Until the task ID is known, teardown can only retire delivery.
fn request_allows_cancellation_notification(method: &str, params: &Value) -> bool {
    method != "initialize" && !(method == "tools/call" && params.get("task").is_some())
}

fn request_requires_same_session(method: &str, params: &Value) -> bool {
    method.starts_with("tasks/") || (method == "tools/call" && params.get("task").is_some())
}

fn task_session_changed_before_dispatch() -> Error {
    tool_err(
        "MCP_DELIVERY_INDETERMINATE",
        "the admitted protocol session changed; this request was not sent or replayed, and earlier task effects may already have occurred",
    )
}

fn task_cleanup_has_authority(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 4096
        && asupersync::Cx::current().is_some_and(|owner| owner.capabilities().io)
}

/// Retain the admitted owner's effect capabilities while masking cancellation
/// only for this bounded cleanup attempt. Never invent an ambient request or
/// refresh credentials so a revoked task can gain new authority during Drop.
fn spawn_task_cleanup(operation: impl Future<Output = Result<()>> + Send + 'static) {
    let Some(cx) = asupersync::Cx::current() else {
        return;
    };
    let owner = crate::agent_cx::AgentCx::from_cx(cx);
    let capabilities = owner.capabilities();
    if !capabilities.io || !capabilities.time || !capabilities.spawn {
        return;
    }
    let Some(runtime) = asupersync::runtime::Runtime::current_handle() else {
        return;
    };
    let _admission = owner.cx().clone().set_current_restricted();
    drop(runtime.try_spawn(async move {
        owner
            .with_current(async {
                let operation = HttpTransport::run_with_deadline(
                    operation,
                    HTTP_CANCEL_TIMEOUT,
                    "MCP task cancellation",
                );
                let mut operation = std::pin::pin!(operation);
                let _ = std::future::poll_fn(|task| owner.masked(|| operation.as_mut().poll(task)))
                    .await;
            })
            .await;
    }));
}

fn validate_http_session_id(session_id: &str) -> Result<()> {
    if session_id.is_empty() || !session_id.bytes().all(|byte| matches!(byte, 0x21..=0x7e)) {
        return Err(tool_err(
            "MCP_PROTOCOL",
            "initialize response Mcp-Session-Id must contain only visible ASCII bytes",
        ));
    }
    super::config::validate_http_header_value(session_id)
        .map_err(|err| tool_err("MCP_PROTOCOL", format!("invalid Mcp-Session-Id: {err}")))
}

fn validate_jsonrpc_response(value: &Value, expected_id: u64) -> Result<Value> {
    let object = value
        .as_object()
        .ok_or_else(|| tool_err("MCP_PROTOCOL", "JSON-RPC response must be an object"))?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(tool_err(
            "MCP_PROTOCOL",
            "JSON-RPC response must declare jsonrpc \"2.0\"",
        ));
    }
    let expected = Value::from(expected_id);
    if object.get("id") != Some(&expected) {
        return Err(tool_err(
            "MCP_PROTOCOL",
            format!(
                "JSON-RPC response id did not match request: expected {expected_id}, received {}",
                object.get("id").unwrap_or(&Value::Null)
            ),
        ));
    }
    if object.contains_key("method") {
        return Err(tool_err(
            "MCP_PROTOCOL",
            "JSON-RPC response must not contain method",
        ));
    }
    match (object.get("result"), object.get("error")) {
        (Some(result), None) => Ok(result.clone()),
        (None, Some(error)) => {
            let error = error
                .as_object()
                .ok_or_else(|| tool_err("MCP_PROTOCOL", "JSON-RPC error must be an object"))?;
            let (code, message) = match (error.get("code"), error.get("message")) {
                (Some(Value::Number(code)), Some(Value::String(message)))
                    if code.is_i64() || code.is_u64() =>
                {
                    (code, message)
                }
                _ => {
                    return Err(tool_err(
                        "MCP_PROTOCOL",
                        "JSON-RPC error requires integer code and string message",
                    ));
                }
            };
            // Discovery uses this transport-owned code to distinguish an
            // optional missing method from server-controlled error prose.
            Err(tool_err(
                "MCP_SERVER_ERROR",
                format!("server error {code}: {message}"),
            ))
        }
        _ => Err(tool_err(
            "MCP_PROTOCOL",
            "JSON-RPC response requires exactly one of result or error",
        )),
    }
}

/// Synchronous SSE envelope helper for focused parser tests. Production reads
/// and handles the response stream incrementally in `receive_sse_response`.
#[cfg(test)]
fn parse_sse_responses(body: &str, expected_id: u64) -> Result<Value> {
    let mut parser = crate::sse::SseParser::new();
    let events = parser.feed(body);
    for event in events {
        let Ok(value) = serde_json::from_str::<Value>(event.data.trim()) else {
            continue;
        };
        if value.get("result").is_some() || value.get("error").is_some() {
            return validate_jsonrpc_response(&value, expected_id);
        }
    }
    Err(tool_err(
        "MCP_PROTOCOL",
        "SSE stream ended without a JSON-RPC response",
    ))
}

#[async_trait]
impl McpTransport for HttpTransport {
    fn authentication_required(&self) -> bool {
        self.authentication_failed.load(Ordering::Acquire)
    }

    fn configure_workspace_root(&self, workspace: &Path) -> Result<()> {
        self.roots.configure(workspace)
    }

    fn configure_context_updates(
        &self,
        inbox: std::sync::Arc<super::updates::ContextUpdates>,
    ) -> Result<()> {
        self.roots.configure_context_updates(inbox)
    }

    fn context_update_connection(&self) -> Option<&super::updates::ContextUpdateConnection> {
        self.roots.updates.get()
    }

    fn client_capabilities(&self) -> Value {
        self.roots.capabilities()
    }

    fn task_capabilities(&self) -> TaskCapabilities {
        Self::lock(&self.session).task_capabilities
    }

    fn record_initialize_result(&self, result: &Value) -> Result<()> {
        let version = validate_initialize_result(result)?;
        let capabilities = TaskCapabilities::from_initialize(result)?;
        let context_capabilities = super::updates::UpdateCapabilities::from_initialize(result)?;
        let session = Self::lock(&self.session);
        if session.protocol_version.as_deref() != Some(version)
            || session.task_capabilities != capabilities
        {
            return Err(tool_err(
                "MCP_PROTOCOL",
                "HTTP initialize metadata does not match its negotiated session",
            ));
        }
        if let Some(updates) = self.roots.updates.get() {
            updates.initialize(session.generation, context_capabilities)?;
        }
        Ok(())
    }

    fn cancel_task(&self, task_id: &str, generation: u64) {
        if !task_cleanup_has_authority(task_id) {
            return;
        }
        let wire_state = {
            let session = Self::lock(&self.session);
            if session.generation != generation || !session.task_capabilities.cancel {
                return;
            }
            HttpWireState {
                generation,
                session_id: session.session_id.clone(),
                protocol_version: session.protocol_version.clone(),
            }
        };
        let Ok(request_id) = self.next_request_id() else {
            return;
        };
        let cancellation = HttpCancellationDispatch {
            client: self.client.clone(),
            url: self.url.clone(),
            headers: self.headers.clone(),
            authentication: self.authentication.clone(),
            wire_state,
            request_id,
            task_id: Some(task_id.to_string()),
        };
        // This exact wire snapshot remains usable for cleanup after abort.
        // It cannot follow a newer session, even if renewal races scheduling.
        spawn_task_cleanup(cancellation.send_inner());
    }

    fn progress_registry(&self) -> Option<&std::sync::Arc<ProgressRegistry>> {
        Some(&self.progress)
    }

    fn elicitation_registry(
        &self,
    ) -> Option<&std::sync::Arc<super::elicitation::ElicitationRegistry>> {
        Some(&self.roots.elicitation)
    }

    async fn respond_to_server_request(&self, response: Value, generation: u64) -> Result<()> {
        let wire_state = self.wire_state();
        if wire_state.generation != generation || !self.is_alive() {
            return Err(tool_err(
                "MCP_TRANSPORT_SUPERSEDED",
                "elicitation protocol session changed",
            ));
        }
        // This snapshot, not the latest mutable session, supplies every wire
        // header. The tool's owner/deadline also bounds the nested response.
        self.send_server_response(&response, &wire_state).await
    }

    fn progress_generation(&self) -> u64 {
        self.session_generation()
    }

    fn take_tools_list_changed(&self) -> bool {
        let current = self.session_generation().wrapping_add(1);
        self.tools_list_changed_generation.swap(0, Ordering::AcqRel) == current
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let cx = crate::agent_cx::AgentCx::for_current_or_request();
        let _lane =
            asupersync::sync::OwnedMutexGuard::lock(std::sync::Arc::clone(&self.lane), cx.cx())
                .await
                .map_err(|_| tool_err("MCP_CANCELLED", "cancelled by ambient context"))?;
        if method == "initialize" {
            self.ensure_explicit_initialize_admissible()?;
        }
        let result = match self.request_once(method, &params, timeout).await {
            Err(error)
                if request_requires_same_session(method, &params) && is_session_expired(&error) =>
            {
                // A task ID and its admitted execution metadata belong to the
                // original logical session. Even a definite 404 cannot grant
                // permission to create/retrieve it under a replacement session.
                self.abort();
                Err(error)
            }
            Err(error) if method != "initialize" && is_session_expired(&error) => {
                // A session-specific 404 proves the server rejected delivery,
                // so exactly one reinitialize and replay is safe. There is no
                // loop: a second 404 is returned to the caller.
                self.renew_session().await?;
                let result = self.request_once(method, &params, timeout).await;
                if let Err(error) = &result
                    && is_session_expired(error)
                {
                    self.abort();
                }
                result
            }
            result => result,
        };
        if let Err(error) = &result
            && is_delivery_indeterminate(error)
        {
            self.abort();
        }
        result
    }

    async fn request_in_task_generation(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        dispatch: std::sync::Arc<RequestDispatch>,
        generation: u64,
    ) -> Result<Value> {
        let owner = crate::agent_cx::AgentCx::for_current_or_request();
        owner
            .checkpoint()
            .map_err(|_| tool_err("MCP_CANCELLED", "cancelled before HTTP admission"))?;
        if timeout.is_zero() {
            return Err(tool_err("MCP_TIMEOUT", "request timed out before dispatch"));
        }
        let _lane =
            asupersync::sync::OwnedMutexGuard::lock(std::sync::Arc::clone(&self.lane), owner.cx())
                .await
                .map_err(|_| tool_err("MCP_CANCELLED", "cancelled before HTTP admission"))?;
        // Another request may renew while this one waits for the lane. Check
        // only after admission and retain that exact wire state through auth,
        // dispatch, SSE responses, and request-id cancellation. Background
        // expiry may retire this state, but cannot redirect it to a successor.
        let wire_state = self.wire_state();
        if wire_state.generation != generation {
            return Err(task_session_changed_before_dispatch());
        }
        if method == "initialize" {
            self.ensure_explicit_initialize_admissible()?;
        }
        validate_outgoing_params(method, &params)?;
        if !self.is_alive() {
            return Err(tool_err(
                "MCP_TRANSPORT_UNAVAILABLE",
                "HTTP transport was aborted before request dispatch",
            ));
        }
        if !dispatch.claim() {
            return Err(tool_err(
                "MCP_CANCELLED",
                "request revoked before HTTP dispatch",
            ));
        }
        let result = self
            .request_once_with_wire_state(method, &params, timeout, &wire_state)
            .await;
        if let Err(error) = &result
            && (is_session_expired(error) || is_delivery_indeterminate(error))
        {
            // The manager's catalog or task ID never authorizes replacement
            // session execution, even for an ordinary synchronous tools/call.
            self.abort();
        }
        result
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let cx = crate::agent_cx::AgentCx::for_current_or_request();
        let _lane =
            asupersync::sync::OwnedMutexGuard::lock(std::sync::Arc::clone(&self.lane), cx.cx())
                .await
                .map_err(|_| tool_err("MCP_CANCELLED", "cancelled by ambient context"))?;
        match self.notify_once(method, &params).await {
            Err(error) if is_session_expired(&error) => {
                self.renew_session().await?;
                if method == "notifications/initialized" {
                    Ok(())
                } else {
                    let result = self.notify_once(method, &params).await;
                    if let Err(error) = &result
                        && is_session_expired(error)
                    {
                        self.abort();
                    }
                    result
                }
            }
            result => result,
        }
    }

    fn is_alive(&self) -> bool {
        self.alive.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn abort(&self) {
        // Serialize terminal admission with initialize-state publication.
        let session = Self::lock(&self.session);
        self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(updates) = self.roots.updates.get() {
            updates.retire(session.generation);
        }
        drop(session);
        self.abort_notify.notify_waiters();
    }

    fn abort_in_generation(&self, generation: u64) -> bool {
        let session = Self::lock(&self.session);
        if session.generation != generation {
            return false;
        }
        // A failed request may have already stopped this session. Its owner
        // must still detach it, while an obsolete owner must leave any newly
        // negotiated generation untouched.
        self.alive.store(false, Ordering::SeqCst);
        if let Some(updates) = self.roots.updates.get() {
            updates.retire(generation);
        }
        drop(session);
        self.abort_notify.notify_waiters();
        true
    }

    async fn activate(self: std::sync::Arc<Self>) -> Result<()> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err(tool_err(
                "MCP_TRANSPORT_UNAVAILABLE",
                "cannot activate an aborted HTTP transport",
            ));
        }
        if self
            .listener_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(());
        }
        let mut activation = PendingHttpListener {
            started: &self.listener_started,
            armed: true,
        };
        let Some(runtime) = asupersync::runtime::Runtime::current_handle() else {
            return Err(tool_err(
                "MCP_RUNTIME_UNAVAILABLE",
                "cannot start the HTTP server-event listener outside an active runtime",
            ));
        };
        let wire_state = self.wire_state();
        if !self.session_is_initialized(wire_state.generation) {
            return Err(tool_err(
                "MCP_PROTOCOL",
                "cannot activate HTTP server events before the initialized notification completes",
            ));
        }
        let first = match self
            .run_until_abort(self.open_event_stream(&wire_state, None, None))
            .await
        {
            Ok(HttpEventStreamOpen::Stream(response)) => Some(response),
            Ok(HttpEventStreamOpen::Unsupported) => None,
            Ok(HttpEventStreamOpen::SessionExpired) => {
                self.abort();
                return Err(tool_err(
                    "MCP_SESSION_EXPIRED",
                    "server rejected the active GET stream session during activation",
                ));
            }
            Err(error) => {
                self.abort();
                return Err(error);
            }
        };
        if self.session_generation() != wire_state.generation {
            self.abort();
            return Err(tool_err(
                "MCP_SESSION_CHANGED",
                "HTTP session changed while activating its GET stream",
            ));
        }
        let listener_transport = std::sync::Arc::clone(&self);
        if let Err(error) = runtime.try_spawn(async move {
            let supervisor = listener_transport
                .run_until_abort(listener_transport.run_server_event_supervisor(wire_state, first));
            // Boxed: clippy::large_futures.
            let result = Box::pin(supervisor).await;
            if let Err(error) = result
                && listener_transport.is_alive()
            {
                tracing::warn!(error = %error, "MCP HTTP server-event listener failed");
            }
        }) {
            return Err(tool_err(
                "MCP_RUNTIME_UNAVAILABLE",
                format!("failed to start HTTP server-event listener: {error}"),
            ));
        }
        activation.armed = false;
        Ok(())
    }

    async fn close(&self) {
        // Atomically reject new publication and take the latest session, then
        // tell the server to discard exactly that captured state.
        let wire_state = self.seal_and_take_session();
        let _ = self.send_session_delete(wire_state).await;
    }

    fn diagnostics_tail(&self) -> String {
        format!("http transport to {}", redacted_origin(&self.url))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Captured (headers, body) pairs shared with a fixture server thread.
    type CapturedRequests = std::sync::Arc<std::sync::Mutex<Vec<(Vec<(String, String)>, String)>>>;

    #[test]
    fn redacted_origin_drops_userinfo_path_and_query() {
        assert_eq!(
            redacted_origin("https://user:s3cret@mcp.example.com:8443/t/abc?token=xyz#f"),
            "https://mcp.example.com:8443"
        );
        assert_eq!(
            redacted_origin("http://127.0.0.1/mcp?key=1"),
            "http://127.0.0.1"
        );
        assert_eq!(redacted_origin("not a url"), "<unparseable url>");
    }

    #[test]
    // Naive count is fine at this data size; not worth a dependency.
    #[allow(clippy::naive_bytecount)]
    fn stdio_encoding_is_one_compact_json_line() {
        let value = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "text": "first\nsecond" },
        });
        let encoded = encode_stdio_message(&value).expect("encode");
        assert_eq!(encoded.last(), Some(&b'\n'));
        assert_eq!(encoded.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert!(!encoded.starts_with(b"Content-Length:"));
        let decoded: Value =
            serde_json::from_slice(&encoded[..encoded.len() - 1]).expect("decode JSON line");
        assert_eq!(decoded, value);
    }

    #[test]
    fn stdio_encoding_stops_at_the_configured_cap() {
        let value = serde_json::json!({"text": "\0\0\0\0"});
        let mut writer = CappedJsonWriter::new(8);
        let error = serde_json::to_writer(&mut writer, &value)
            .expect_err("escaped JSON must exceed the small cap");
        assert!(
            writer.exceeded,
            "cap error must be distinguished from JSON errors"
        );
        assert!(
            writer.bytes.len() <= 8,
            "capped writer over-allocated: {error}"
        );

        let error = encode_stdio_message_with_limit(&value, 8)
            .expect_err("outbound encoder must surface its cap");
        assert!(matches!(error, McpStdioError::Request(_)));
        assert!(error.message().contains("exceeds 8 bytes"));
    }

    #[test]
    fn stdio_writer_queue_reports_predispatch_backpressure_without_dropping_queued_work() {
        let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel(1);
        try_enqueue_client_command(&writer_tx, WriterCommand::Message(vec![1]))
            .expect("first command fills the queue");
        let error = try_enqueue_client_command(&writer_tx, WriterCommand::Message(vec![2]))
            .expect_err("second command must observe bounded backpressure");
        assert!(matches!(error, McpStdioError::Backpressure(_)));
        assert!(!error.breaks_transport());
        let WriterCommand::Message(message) = writer_rx.recv().expect("queued command remains")
        else {
            panic!("expected queued message");
        };
        assert_eq!(message, vec![1]);
        let pending = Mutex::new(HashMap::new());
        let alive = AtomicBool::new(true);
        let closing = AtomicBool::new(true);
        let tree_cleanup_state = Mutex::new(TreeCleanupState::Pending);
        stop_reader_connection(
            &writer_tx,
            &pending,
            &alive,
            &closing,
            &tree_cleanup_state,
            0,
            McpStdioError::Closed("test shutdown".to_string()),
        );
        assert!(matches!(
            writer_rx
                .recv()
                .expect("terminal connection stop wakes idle writer"),
            WriterCommand::Close
        ));
    }

    #[test]
    fn stdio_writer_shutdown_survives_a_full_cancellation_queue() {
        struct HeldFirstWrite {
            entered: Option<std::sync::mpsc::Sender<()>>,
            release: std::sync::Arc<(Mutex<bool>, std::sync::Condvar)>,
        }

        impl Write for HeldFirstWrite {
            // Guard scope is deliberate; tightening drops would change lock-hold semantics.
            #[allow(clippy::significant_drop_tightening)]
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if let Some(entered) = self.entered.take() {
                    let _ = entered.send(());
                    let (released, wake) = &*self.release;
                    let mut released = lock(released);
                    while !*released {
                        released = wake
                            .wait(released)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel(1);
        assert!(
            writer_tx
                .try_send(WriterCommand::Cancellation(vec![1]))
                .is_ok()
        );
        let pending = std::sync::Arc::new(Mutex::new(HashMap::new()));
        let alive = std::sync::Arc::new(AtomicBool::new(true));
        let closing = std::sync::Arc::new(AtomicBool::new(true));
        let tree_cleanup_state = std::sync::Arc::new(Mutex::new(TreeCleanupState::Pending));
        let release = std::sync::Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let writer_release = std::sync::Arc::clone(&release);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer_pending = std::sync::Arc::clone(&pending);
        let writer_alive = std::sync::Arc::clone(&alive);
        let writer_closing = std::sync::Arc::clone(&closing);
        let writer_cleanup = std::sync::Arc::clone(&tree_cleanup_state);
        let writer = std::thread::spawn(move || {
            writer_loop(
                HeldFirstWrite {
                    entered: Some(entered_tx),
                    release: writer_release,
                },
                writer_rx,
                writer_pending,
                writer_alive,
                writer_closing,
                writer_cleanup,
                0,
            );
            let _ = done_tx.send(());
        });
        let first_write_entered = entered_rx.recv_timeout(Duration::from_millis(500)).is_ok();
        let second_cancellation_queued = writer_tx
            .try_send(WriterCommand::Cancellation(vec![2]))
            .is_ok();

        // Release the held first write only after the full-queue wake attempt.
        // With the required state-before-wake order, the queued cancellation
        // observes `alive=false` and exits. Reversing that order lets it write
        // and block in recv, producing a bounded red result here.
        let mut completed_after_wake = false;
        ReaderConnectionStop {
            writer_tx: &writer_tx,
            pending: &pending,
            alive: &alive,
            closing: &closing,
            tree_cleanup_state: &tree_cleanup_state,
            pid: 0,
        }
        .finish(
            McpStdioError::Closed("test shutdown".to_string()),
            |writer_tx| {
                wake_writer_shutdown(writer_tx);
                let (released, wake) = &*release;
                *lock(released) = true;
                wake.notify_all();
                completed_after_wake = done_rx.recv_timeout(Duration::from_millis(500)).is_ok();
            },
        );
        // Always release and join a mutated writer before asserting so a red
        // test cannot strand its helper thread.
        let (released, wake) = &*release;
        *lock(released) = true;
        wake.notify_all();
        drop(writer_tx);
        writer.join().expect("writer helper");
        assert!(first_write_entered, "writer never entered its first write");
        assert!(
            second_cancellation_queued,
            "test did not establish a full writer queue"
        );
        assert!(
            completed_after_wake,
            "stopped writer must exit after the full-queue wake seam"
        );
    }

    #[cfg(unix)]
    struct HeldStdioPipe {
        pipe: std::io::PipeWriter,
        entered: Option<StdSyncSender<()>>,
        resume: StdReceiver<()>,
    }

    #[cfg(unix)]
    impl Write for HeldStdioPipe {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Some(entered) = self.entered.take() {
                entered
                    .send(())
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                self.resume
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
            }
            self.pipe.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.pipe.flush()
        }
    }

    /// The production queue and pump write to a real pipe whose first write
    /// is held by a handshake. A fixture peer records every frame and returns
    /// correlated replies through the production router. The idle child gives
    /// the unmodified transport an owned process to retire on abandonment.
    #[cfg(unix)]
    pub struct HeldStdioTransport {
        pub(crate) transport: std::sync::Arc<StdioTransport>,
        entered: StdReceiver<()>,
        resume: StdSyncSender<()>,
        writer: Option<std::thread::JoinHandle<()>>,
        server: Option<std::thread::JoinHandle<Vec<Value>>>,
    }

    #[cfg(unix)]
    impl HeldStdioTransport {
        pub(crate) fn new() -> Self {
            let mut command = std::process::Command::new("sleep");
            command
                .arg("60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::tools::isolate_command_process_group(&mut command);
            let child = crate::tools::spawn_command_with_job_discipline(&mut command)
                .expect("owned fixture process");
            let pid = child.id();
            let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel(STDIO_WRITER_QUEUE_CAP);
            let client = McpStdioClient {
                child: Mutex::new(ProcessGuard::new(child, ProcessCleanupMode::ChildOnly)),
                pid,
                writer_tx,
                pending: std::sync::Arc::new(Mutex::new(HashMap::new())),
                progress: std::sync::Arc::new(ProgressRegistry::default()),
                roots: std::sync::Arc::new(ClientRoots::default()),
                tools_list_changed: std::sync::Arc::new(AtomicBool::new(false)),
                next_id: AtomicU64::new(1),
                alive: std::sync::Arc::new(AtomicBool::new(true)),
                closing: std::sync::Arc::new(AtomicBool::new(false)),
                tree_cleanup_state: std::sync::Arc::new(Mutex::new(TreeCleanupState::Pending)),
                stderr_tail: std::sync::Arc::new(Mutex::new(PublicTailBuffer::new())),
            };
            let (reader, pipe) = std::io::pipe().expect("fixture pipe");
            let (entered_tx, entered) = std::sync::mpsc::sync_channel(1);
            let (resume, resume_rx) = std::sync::mpsc::sync_channel(1);
            let pending = std::sync::Arc::clone(&client.pending);
            let alive = std::sync::Arc::clone(&client.alive);
            let closing = std::sync::Arc::clone(&client.closing);
            let cleanup = std::sync::Arc::clone(&client.tree_cleanup_state);
            let writer = std::thread::spawn(move || {
                writer_loop(
                    HeldStdioPipe {
                        pipe,
                        entered: Some(entered_tx),
                        resume: resume_rx,
                    },
                    writer_rx,
                    pending,
                    alive,
                    closing,
                    cleanup,
                    pid,
                );
            });
            let pending = std::sync::Arc::clone(&client.pending);
            let writer_tx = client.writer_tx.clone();
            let server = std::thread::spawn(move || {
                let mut reader = BufReader::new(reader);
                let mut messages = Vec::new();
                while let Some(message) = read_stdio_message(&mut reader).expect("fixture frame") {
                    if let Some(id) = message.get("id") {
                        route_stdio_message(
                            &serde_json::json!({"jsonrpc":"2.0","id":id,"result":message["method"]}),
                            &pending,
                            &writer_tx,
                            &ClientRoots::default(),
                        )
                        .expect("fixture response");
                    }
                    messages.push(message);
                }
                messages
            });
            Self {
                transport: std::sync::Arc::new(StdioTransport {
                    rpc: client,
                    task_capabilities: Mutex::new(TaskCapabilities::default()),
                }),
                entered,
                resume,
                writer: Some(writer),
                server: Some(server),
            }
        }

        pub(crate) fn wait_for_writer(&self) {
            self.entered
                .recv_timeout(Duration::from_secs(5))
                .expect("fixture writer claimed the first request");
        }

        pub(crate) fn release(&self) {
            let _ = self.resume.try_send(());
        }

        pub(crate) fn finish(&mut self) -> Vec<Value> {
            self.release();
            self.transport.rpc.abort();
            self.writer
                .take()
                .expect("fixture writer")
                .join()
                .expect("fixture writer finished");
            self.server
                .take()
                .expect("fixture server")
                .join()
                .expect("fixture server finished")
        }
    }

    #[cfg(unix)]
    impl Drop for HeldStdioTransport {
        fn drop(&mut self) {
            // Release and join on assertion failure too, so a red regression
            // cannot strand its process or either side of the pipe.
            self.release();
            self.transport.rpc.abort();
            if let Some(writer) = self.writer.take() {
                let _ = writer.join();
            }
            if let Some(server) = self.server.take() {
                let _ = server.join();
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn stdio_queued_abandonment_never_dispatches_tools_or_retires_sibling_requests() {
        for ending in ["drop", "cancel", "timeout"] {
            let mut fixture = HeldStdioTransport::new();
            let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
                .build()
                .expect("runtime");
            let owner = crate::agent_cx::AgentCx::from_cx(
                runtime.request_cx_with_budget(asupersync::Budget::new()),
            );
            runtime.block_on(async {
                let mut first = Box::pin(fixture.transport.request(
                    "test/first",
                    Value::Null,
                    Duration::from_secs(10),
                ));
                assert!(futures::poll!(first.as_mut()).is_pending());
                fixture
                    .entered
                    .recv_timeout(Duration::from_secs(5))
                    .expect("first request owns the held writer");
                let timeout = if ending == "timeout" {
                    Duration::from_millis(250)
                } else {
                    Duration::from_secs(10)
                };
                let mut second = Box::pin(owner.with_current(fixture.transport.request(
                    "tools/call",
                    serde_json::json!({"name":"must-not-run","arguments":{}}),
                    timeout,
                )));
                assert!(futures::poll!(second.as_mut()).is_pending());
                assert_eq!(lock(&fixture.transport.rpc.pending).len(), 2);
                match ending {
                    "drop" => drop(second),
                    "cancel" => {
                        owner.cancel_with(asupersync::types::CancelKind::User, Some("fixture"));
                        let error = second.await.expect_err("queued call cancelled");
                        assert!(error.to_string().contains("MCP_CANCELLED"), "{error}");
                    }
                    "timeout" => {
                        let error = second.await.expect_err("queued call timed out");
                        assert!(error.to_string().contains("MCP_TIMEOUT"), "{error}");
                    }
                    _ => unreachable!(),
                }
                assert!(
                    fixture.transport.is_alive(),
                    "{ending} killed an unsent call's server"
                );
                assert_eq!(lock(&fixture.transport.rpc.pending).len(), 1);
                let mut third = Box::pin(fixture.transport.request(
                    "test/third",
                    Value::Null,
                    Duration::from_secs(10),
                ));
                assert!(futures::poll!(third.as_mut()).is_pending());
                assert_eq!(lock(&fixture.transport.rpc.pending).len(), 2);
                fixture.release();
                let (first, third) = futures::join!(first, third);
                assert_eq!(first.expect("first response"), "test/first");
                assert_eq!(third.expect("third response"), "test/third");
                assert!(fixture.transport.is_alive());
                assert!(lock(&fixture.transport.rpc.pending).is_empty());
            });
            let messages = fixture.finish();
            let methods: Vec<_> = messages
                .iter()
                .map(|message| message["method"].as_str().expect("fixture method"))
                .collect();
            assert_eq!(
                methods,
                vec!["test/first", "test/third"],
                "{ending}: {messages:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn stdio_dropping_a_writer_claimed_request_still_retires_the_connection() {
        let mut fixture = HeldStdioTransport::new();
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let mut request = Box::pin(fixture.transport.request(
                "tools/call",
                serde_json::json!({"name":"claimed","arguments":{}}),
                Duration::from_secs(10),
            ));
            assert!(futures::poll!(request.as_mut()).is_pending());
            fixture
                .entered
                .recv_timeout(Duration::from_secs(5))
                .expect("writer claimed the request before cancellation");
            drop(request);
            assert!(
                !fixture.transport.is_alive(),
                "claimed delivery is indeterminate"
            );
            assert!(lock(&fixture.transport.rpc.pending).is_empty());
            assert_eq!(
                *lock(&fixture.transport.rpc.tree_cleanup_state),
                TreeCleanupState::Killed
            );
        });
        let _ = fixture.finish();
    }

    #[cfg(unix)]
    #[test]
    fn stdio_repeated_abandonment_sends_one_cancellation_for_a_claimed_request() {
        let mut fixture = HeldStdioTransport::new();
        let request = fixture
            .transport
            .rpc
            .request(
                "tools/call",
                serde_json::json!({"name":"claimed"}),
                std::sync::Arc::new(RequestDispatch::new()),
            )
            .expect("queued request");
        fixture
            .entered
            .recv_timeout(Duration::from_secs(5))
            .expect("writer claimed the request");
        for _ in 0..2 {
            fixture
                .transport
                .rpc
                .cancel_request(request.id, &request.dispatch, true);
        }
        assert!(lock(&fixture.transport.rpc.pending).is_empty());
        fixture.release();
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime");
        runtime
            .block_on(
                fixture
                    .transport
                    .request("test/next", Value::Null, Duration::from_secs(10)),
            )
            .expect("successor drains the earlier cancellation");
        let messages = fixture.finish();
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert_eq!(messages[0]["method"], "tools/call");
        assert_eq!(messages[1]["method"], "notifications/cancelled");
        assert_eq!(messages[1]["params"]["requestId"], request.id);
        assert_eq!(messages[2]["method"], "test/next");
    }

    #[cfg(unix)]
    #[test]
    fn stdio_task_cancellation_requires_the_negotiated_capability_and_owner() {
        let mut fixture = HeldStdioTransport::new();
        fixture.release();
        let runtime = runtime_for_tests();
        let owner = crate::agent_cx::AgentCx::from_cx(
            runtime.request_cx_with_budget(asupersync::Budget::new()),
        );
        runtime.block_on(owner.with_current(async {
            fixture.transport.cancel_task("unnegotiated", 0);
            fixture
                .transport
                .record_initialize_result(&task_initialize_success_body())
                .expect("task capability");
            {
                let _restricted = owner
                    .cx()
                    .restrict::<asupersync::cx::cap::None>()
                    .set_current_restricted();
                fixture.transport.cancel_task("forbidden-owner", 0);
            }
            fixture.transport.cancel_task("wrong-generation", 1);
            fixture.transport.cancel_task("owned", 0);
            // This response proves the production writer drained the earlier
            // task cancellation; its unobserved reply must not poison routing.
            let next = fixture
                .transport
                .request("test/next", Value::Null, Duration::from_secs(2))
                .await
                .expect("connection remains usable");
            assert_eq!(next, "test/next");
            assert!(lock(&fixture.transport.rpc.pending).is_empty());
        }));
        let messages = fixture.finish();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(messages[0]["method"], "tasks/cancel");
        assert_eq!(messages[0]["params"], serde_json::json!({"taskId":"owned"}));
        assert!(messages[0]["id"].is_number());
        assert_eq!(messages[1]["method"], "test/next");
    }

    #[cfg(unix)]
    #[test]
    fn stdio_zero_budget_and_precancelled_calls_are_rejected_before_queue_admission() {
        let mut fixture = HeldStdioTransport::new();
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime");
        let owner = crate::agent_cx::AgentCx::from_cx(
            runtime.request_cx_with_budget(asupersync::Budget::new()),
        );
        runtime.block_on(async {
            let error = fixture
                .transport
                .request("tools/call", Value::Null, Duration::ZERO)
                .await
                .expect_err("zero request budget");
            assert!(error.to_string().contains("MCP_TIMEOUT"), "{error}");
            owner.cancel_with(
                asupersync::types::CancelKind::User,
                Some("before admission"),
            );
            let error = owner
                .with_current(fixture.transport.request(
                    "tools/call",
                    Value::Null,
                    Duration::from_secs(10),
                ))
                .await
                .expect_err("cancelled owner");
            assert!(error.to_string().contains("MCP_CANCELLED"), "{error}");
            assert_eq!(fixture.transport.rpc.next_id.load(Ordering::SeqCst), 1);
            assert!(lock(&fixture.transport.rpc.pending).is_empty());
            assert!(fixture.transport.is_alive());
        });
        assert!(fixture.finish().is_empty());
    }

    #[test]
    fn stdio_reader_preserves_back_to_back_messages() {
        let first = serde_json::json!({"jsonrpc":"2.0","id":1,"result":{}});
        let second = serde_json::json!({"jsonrpc":"2.0","id":2,"result":42});
        let mut bytes = encode_stdio_message(&first).expect("first");
        bytes.extend_from_slice(&encode_stdio_message(&second).expect("second"));
        let mut reader = BufReader::new(bytes.as_slice());
        assert_eq!(
            read_stdio_message(&mut reader).expect("first read"),
            Some(first)
        );
        assert_eq!(
            read_stdio_message(&mut reader).expect("second read"),
            Some(second)
        );
        assert_eq!(read_stdio_message(&mut reader).expect("EOF"), None);
    }

    #[test]
    fn stdio_reader_rejects_lsp_malformed_oversize_and_partial_lines() {
        let mut lsp = BufReader::new(b"Content-Length: 2\r\n\r\n{}".as_slice());
        assert_eq!(
            read_stdio_message_with_limit(&mut lsp, 64)
                .expect_err("LSP framing must not parse")
                .kind(),
            std::io::ErrorKind::InvalidData
        );

        let mut malformed = BufReader::new(b"{not-json}\n".as_slice());
        assert_eq!(
            read_stdio_message_with_limit(&mut malformed, 64)
                .expect_err("malformed JSON must fail")
                .kind(),
            std::io::ErrorKind::InvalidData
        );

        let mut oversize = BufReader::new(b"123456789\n".as_slice());
        assert_eq!(
            read_stdio_message_with_limit(&mut oversize, 8)
                .expect_err("oversize line must fail")
                .kind(),
            std::io::ErrorKind::InvalidData
        );

        let mut partial = BufReader::new(b"{}".as_slice());
        assert_eq!(
            read_stdio_message_with_limit(&mut partial, 8)
                .expect_err("unterminated final line must fail")
                .kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn stdio_router_validates_envelopes_and_correlates_exact_ids() {
        let pending: StdioPending = Mutex::new(HashMap::new());
        let (completion_tx, completion_rx) = std::sync::mpsc::sync_channel(1);
        lock(&pending).insert(7, completion_tx);
        let (writer_tx, _writer_rx) = std::sync::mpsc::sync_channel(1);

        route_stdio_message(
            &serde_json::json!({"jsonrpc":"2.0","id":8,"result":"wrong"}),
            &pending,
            &writer_tx,
            &ClientRoots::default(),
        )
        .expect("unknown late id is ignored");
        assert!(matches!(
            completion_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        route_stdio_message(
            &serde_json::json!({"jsonrpc":"2.0","id":7,"result":"right"}),
            &pending,
            &writer_tx,
            &ClientRoots::default(),
        )
        .expect("matching response");
        assert_eq!(
            completion_rx.recv().expect("completion").expect("success"),
            serde_json::json!("right")
        );

        for malformed in [
            serde_json::json!({"id":1,"result":null}),
            serde_json::json!({"jsonrpc":"2.0","id":"1","result":null}),
            serde_json::json!({"jsonrpc":"2.0","id":1}),
            serde_json::json!({"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-1,"message":"both"}}),
            serde_json::json!({"jsonrpc":"2.0","id":1,"error":{"code":"bad","message":"x"}}),
        ] {
            assert!(
                matches!(
                    route_stdio_message(&malformed, &pending, &writer_tx, &ClientRoots::default()),
                    Err(McpStdioError::Protocol(_))
                ),
                "malformed response was accepted: {malformed}"
            );
        }
    }

    #[test]
    fn stdio_router_handles_ping_and_rejects_unsupported_server_requests() {
        let pending: StdioPending = Mutex::new(HashMap::new());
        let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel(2);
        route_stdio_message(
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": "ping-1",
                "method": "ping",
            }),
            &pending,
            &writer_tx,
            &ClientRoots::default(),
        )
        .expect("ping response");
        let WriterCommand::Message(message) = writer_rx.recv().expect("ping writer command") else {
            panic!("expected JSON-RPC ping response message");
        };
        let response: Value =
            serde_json::from_slice(&message[..message.len() - 1]).expect("ping response JSON");
        assert_eq!(
            response,
            serde_json::json!({"jsonrpc":"2.0","id":"ping-1","result":{}})
        );

        route_stdio_message(
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": "server-request-1",
                "method": "sampling/unsupported",
                "params": {},
            }),
            &pending,
            &writer_tx,
            &ClientRoots::default(),
        )
        .expect("unsupported request response");
        let WriterCommand::Message(message) = writer_rx.recv().expect("writer command") else {
            panic!("expected JSON-RPC response message");
        };
        let response: Value =
            serde_json::from_slice(&message[..message.len() - 1]).expect("response JSON");
        assert_eq!(response["id"], "server-request-1");
        assert_eq!(response["error"]["code"], -32601);
    }

    #[test]
    fn stdio_stderr_escapes_terminal_and_bidi_controls() {
        assert_eq!(
            sanitize_stderr("ok\u{1b}[31m\u{202e}end\n"),
            "ok\\u{1b}[31m\\u{202e}end\n"
        );
    }

    #[test]
    fn sse_parse_extracts_result() {
        let body =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[]}}\n\n";
        let value = parse_sse_responses(body, 1).expect("result");
        assert_eq!(value["tools"], serde_json::json!([]));
    }

    #[test]
    fn sse_parse_surfaces_error() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32601,\"message\":\"no method\"}}\n\n";
        let err = parse_sse_responses(body, 1).expect_err("error");
        assert!(err.to_string().contains("no method"), "{err}");
    }

    #[test]
    fn sse_parse_skips_non_rpc_events() {
        let body = "event: ping\ndata: {}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":42}\n\n";
        let value = parse_sse_responses(body, 2).expect("result after skip");
        assert_eq!(value, serde_json::json!(42));
    }

    #[test]
    fn sse_parse_rejects_wrong_response_version_and_id() {
        for body in [
            "event: message\ndata: {\"jsonrpc\":\"1.0\",\"id\":7,\"result\":42}\n\n",
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":8,\"result\":42}\n\n",
        ] {
            let error = parse_sse_responses(body, 7)
                .expect_err("a mismatched SSE response envelope must fail");
            assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
        }
    }

    #[test]
    fn sse_parse_requires_response() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n";
        assert!(parse_sse_responses(body, 1).is_err());
    }

    #[test]
    fn http_sse_decodes_only_through_the_event_being_handled() {
        for mut decoder in [
            BoundedHttpSseDecoder::new(),
            BoundedHttpSseDecoder::for_server_events(),
        ] {
            let wire = b"id: r1\r\ndata: first\r\n\r\nretry: 9000\ndata: later\n\n".to_vec();
            let wire_ptr = wire.as_ptr();
            let text = decoder.decode_chunk(wire).expect("valid chunk");
            assert_eq!(text.as_ptr(), wire_ptr, "reuse the UTF-8 wire allocation");
            let first = decoder.parser.events(&text).next().expect("first event");
            assert_eq!(first.data, "first");
            assert_eq!(first.id.as_deref(), Some("r1"));
            assert!(first.id_was_explicit);
            // A request can return now. A parser that eagerly expanded the
            // entire transport chunk would have applied the later retry.
            assert_eq!(decoder.retry_interval_ms(), None);
        }
    }

    #[test]
    fn http_sse_rejects_malformed_chunks_before_dispatch_and_partial_utf8_at_eof() {
        let mut decoder = BoundedHttpSseDecoder::new();
        let invalid = b"data: complete\n\n\xff".to_vec();
        assert!(decoder.decode_chunk(invalid).is_err());
        assert!(decoder.finish().unwrap().is_none());
        let prefix = decoder.decode_chunk(b"data: x\xf0\x9f".to_vec()).unwrap();
        assert!(decoder.parser.events(&prefix).next().is_none());
        assert!(decoder.finish().is_err());
    }

    #[test]
    fn http_server_event_budget_resets_without_relaxing_post_response_limits() {
        let text = "snow 雪 résumé ".repeat(4096);
        for ending in ["\n", "\r\n", "\r"] {
            let wire = format!(": keepalive{ending}{ending}data: {text}{ending}{ending}");
            let count = MAX_HTTP_BODY / wire.len() + 2;
            let mut server_events = BoundedHttpSseDecoder::for_server_events();
            let mut response = BoundedHttpSseDecoder::new();
            let mut response_refused = false;
            let mut delivered = 0;
            for _ in 0..count {
                // Split UTF-8, CRLF, and the empty-line delimiter across feeds.
                for chunk in wire.as_bytes().chunks(4093) {
                    let part = server_events
                        .decode_chunk(chunk.to_vec())
                        .expect("bounded server event");
                    for event in server_events.parser.events(&part) {
                        assert_eq!(event.data, text);
                        delivered += 1;
                    }
                    if !response_refused && let Err(error) = response.decode_chunk(chunk.to_vec()) {
                        assert!(error.to_string().contains("SSE response exceeded"));
                        response_refused = true;
                    }
                }
            }
            if let Some(event) = server_events.finish().expect("complete UTF-8") {
                assert_eq!(event.data, text);
                delivered += 1;
            }
            assert_eq!(delivered, count, "one event per complete wire frame");
            assert!(response_refused, "POST responses keep their aggregate cap");
        }
    }

    #[test]
    fn http_server_event_budget_rejects_complete_and_unfinished_oversized_frames() {
        let payload = "x".repeat(MAX_HTTP_BODY);
        for (prefix, suffix) in [
            ("data: ", ""),
            ("data: ", "\n\n"),
            ("id: ", "\r\n\r\n"),
            (": ", "\n\n"),
        ] {
            let wire = format!("{prefix}{payload}{suffix}");
            let mut decoder = BoundedHttpSseDecoder::for_server_events();
            let error = decoder
                .decode_chunk(wire.into_bytes())
                .expect_err("oversized event");
            assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
            assert!(error.to_string().contains("event exceeds"), "{error}");
            assert!(
                decoder.pending_utf8.is_empty(),
                "refuse before copying the oversized input into the decoder"
            );
        }

        // A per-line cap alone is insufficient: data lines belong to one
        // pending event until a blank line arrives.
        let line = format!("data: {}\n", "x".repeat(64 * 1024));
        let mut decoder = BoundedHttpSseDecoder::for_server_events();
        let mut refused = false;
        for _ in 0..(MAX_HTTP_BODY / line.len() + 2) {
            match decoder.decode_chunk(line.as_bytes().to_vec()) {
                Ok(text) => assert!(
                    decoder.parser.events(&text).next().is_none(),
                    "no complete frame yet"
                ),
                Err(error) => {
                    assert!(error.to_string().contains("event exceeds"), "{error}");
                    refused = true;
                    break;
                }
            }
        }
        assert!(refused, "unfinished multiline events retain a shared cap");
    }

    #[test]
    fn http_transport_rejects_protocol_owned_and_unsafe_custom_headers() {
        for headers in [
            vec![(
                "Mcp-Protocol-Version".to_string(),
                MCP_PROTOCOL_VERSION.to_string(),
            )],
            vec![("Mcp-Session-Id".to_string(), "caller-owned".to_string())],
            vec![("X-Test".to_string(), "line\nforge".to_string())],
        ] {
            let error = HttpTransport::new("http://127.0.0.1:1/mcp", headers)
                .err()
                .expect("unsafe or protocol-owned custom header must fail closed");
            assert!(error.to_string().contains("MCP_CONFIG_INVALID"), "{error}");
        }
    }

    #[test]
    fn http_abort_cancels_in_flight_work_and_rejects_later_dispatch() {
        let transport = std::sync::Arc::new(
            HttpTransport::new("http://127.0.0.1:1/mcp", Vec::new()).expect("HTTP transport"),
        );
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let aborting_transport = std::sync::Arc::clone(&transport);
        let aborter = std::thread::spawn(move || {
            let operation_started = started_rx.recv_timeout(Duration::from_secs(1)).is_ok();
            aborting_transport.abort();
            operation_started
        });
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime");
        let guarded_result = runtime.block_on(async {
            let cx = crate::agent_cx::AgentCx::for_current_or_request();
            let now = cx
                .cx()
                .timer_driver()
                .map_or_else(asupersync::time::wall_now, |timer| timer.now());
            asupersync::time::timeout(
                now,
                Duration::from_secs(2),
                Box::pin(transport.run_until_abort(async move {
                    started_tx.send(()).expect("signal operation start");
                    futures::future::pending::<Result<Value>>().await
                })),
            )
            .await
        });
        let operation_started = aborter.join().expect("abort thread");
        let error = guarded_result
            .expect("abort cancellation test exceeded its outer watchdog")
            .expect_err("abort must cancel the in-flight operation");
        assert!(
            operation_started,
            "the controlled operation must be polled before abort"
        );
        assert!(error.to_string().contains("MCP_TRANSPORT_CLOSED"));
        assert!(!transport.is_alive());

        let error = runtime
            .block_on(transport.request("tools/list", serde_json::json!({}), Duration::MAX))
            .expect_err("an aborted HTTP transport must reject later dispatch");
        assert!(error.to_string().contains("MCP_TRANSPORT_UNAVAILABLE"));
    }

    // ===== bd-zz6yo: streamable HTTP protocol contract =====

    /// Render a scripted response after substituting the request id.
    ///
    /// The placeholder and the decimal id can have different byte lengths, so
    /// a response template with `Content-Length` must be reframed after the
    /// substitution. Chunked responses have no such header and pass through.
    fn render_scripted_response(response: &str, request_id: &str) -> String {
        if !response.contains("__ECHO_ID__") {
            return response.to_string();
        }
        let mut rendered = response.replace("__ECHO_ID__", request_id);
        let Some(headers_end) = rendered.find("\r\n\r\n") else {
            return rendered;
        };
        let body_len = rendered.len().saturating_sub(headers_end + 4);
        let lowercase_headers = rendered[..headers_end].to_ascii_lowercase();
        let marker = "\r\ncontent-length:";
        let Some(marker_start) = lowercase_headers.find(marker) else {
            return rendered;
        };
        let value_start = marker_start + marker.len();
        let value_end = rendered[value_start..headers_end]
            .find("\r\n")
            .map_or(headers_end, |offset| value_start + offset);
        rendered.replace_range(value_start..value_end, &format!(" {body_len}"));
        rendered
    }

    /// One-connection-per-request HTTP fixture: serves scripted responses in
    /// order, captures each request's headers/body, and replaces the
    /// __ECHO_ID__ token with the captured request's JSON-RPC id so scripted
    /// results always satisfy the exact-id rule regardless of transport
    /// id allocation. An empty response closes the accepted connection before
    /// sending any HTTP headers, exercising native establishment failures.
    struct ScriptedHttpServer {
        addr: std::net::SocketAddr,
        captured: CapturedRequests,
        request_lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        stopping: std::sync::Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl ScriptedHttpServer {
        fn start(responses: Vec<String>) -> Self {
            let listener =
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind scripted http server");
            let addr = listener.local_addr().expect("listener addr");
            let captured: CapturedRequests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured_for_thread = std::sync::Arc::clone(&captured);
            let request_lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let request_lines_for_thread = std::sync::Arc::clone(&request_lines);
            let stopping = std::sync::Arc::new(AtomicBool::new(false));
            let stopping_for_thread = std::sync::Arc::clone(&stopping);
            let handle = std::thread::spawn(move || {
                for response in responses {
                    if stopping_for_thread.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stopping_for_thread.load(Ordering::SeqCst) {
                        break;
                    }
                    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                    let mut reader =
                        std::io::BufReader::new(stream.try_clone().expect("clone stream"));
                    let mut request_line = String::new();
                    if std::io::BufRead::read_line(&mut reader, &mut request_line).is_err() {
                        break;
                    }
                    request_lines_for_thread
                        .lock()
                        .expect("request-line capture lock")
                        .push(request_line.trim_end().to_string());
                    let mut headers: Vec<(String, String)> = Vec::new();
                    let mut content_length = 0usize;
                    let mut request_body_id: Option<u64> = None;
                    loop {
                        let mut line = String::new();
                        match std::io::BufRead::read_line(&mut reader, &mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let trimmed = line.trim_end();
                                if trimmed.is_empty() {
                                    break;
                                }
                                if let Some((name, value)) = trimmed.split_once(':') {
                                    let name = name.trim().to_string();
                                    let value = value.trim().to_string();
                                    if name.eq_ignore_ascii_case("content-length") {
                                        content_length = value.parse().unwrap_or(0);
                                    }
                                    headers.push((name, value));
                                }
                            }
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    if content_length > 0 {
                        std::io::Read::read_exact(&mut reader, &mut body).ok();
                    }
                    let body_text = String::from_utf8_lossy(&body).to_string();
                    if request_body_id.is_none() {
                        request_body_id = body_text.split("\"id\":").nth(1).and_then(|rest| {
                            rest.chars()
                                .take_while(char::is_ascii_digit)
                                .collect::<String>()
                                .parse::<u64>()
                                .ok()
                        });
                    }
                    captured_for_thread
                        .lock()
                        .expect("capture lock")
                        .push((headers, body_text));
                    let id_text =
                        request_body_id.map_or_else(|| "null".to_string(), |n| n.to_string());
                    let response = render_scripted_response(&response, &id_text);
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self {
                addr,
                captured,
                request_lines,
                stopping,
                handle: Some(handle),
            }
        }

        fn captured(&self) -> Vec<(Vec<(String, String)>, String)> {
            self.captured.lock().expect("capture lock").clone()
        }

        fn request_lines(&self) -> Vec<String> {
            self.request_lines
                .lock()
                .expect("request-line capture lock")
                .clone()
        }

        fn url(&self) -> String {
            format!("http://{}/mcp", self.addr)
        }
    }

    impl Drop for ScriptedHttpServer {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                if !handle.is_finished() {
                    let _ = std::net::TcpStream::connect(self.addr);
                }
                let _ = handle.join();
            }
        }
    }

    /// Hold one response while still accepting later requests. This exposes a
    /// speculative GET during an unacknowledged handshake, rather than hiding
    /// it in the listener's accept queue until the response is released.
    struct HeldHttpResponseServer {
        server: ScriptedHttpServer,
        held: std::sync::Arc<AtomicBool>,
        release: std::sync::Arc<AtomicBool>,
    }

    impl HeldHttpResponseServer {
        #[allow(clippy::too_many_lines)]
        fn start(responses: Vec<String>, held_index: usize) -> Self {
            let listener =
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind held-response server");
            let addr = listener.local_addr().expect("listener addr");
            let captured: CapturedRequests = std::sync::Arc::default();
            let request_lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let stopping = std::sync::Arc::new(AtomicBool::new(false));
            let held = std::sync::Arc::new(AtomicBool::new(false));
            let release = std::sync::Arc::new(AtomicBool::new(false));
            let captured_worker = std::sync::Arc::clone(&captured);
            let lines_worker = std::sync::Arc::clone(&request_lines);
            let stopping_worker = std::sync::Arc::clone(&stopping);
            let held_worker = std::sync::Arc::clone(&held);
            let release_worker = std::sync::Arc::clone(&release);
            let handle = std::thread::spawn(move || {
                let mut holder = None;
                for (index, response) in responses.into_iter().enumerate() {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stopping_worker.load(Ordering::Acquire) {
                        break;
                    }
                    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
                    let mut reader =
                        std::io::BufReader::new(stream.try_clone().expect("clone request stream"));
                    let mut line = String::new();
                    std::io::BufRead::read_line(&mut reader, &mut line)
                        .expect("read held request line");
                    lines_worker
                        .lock()
                        .expect("request lines")
                        .push(line.trim_end().to_string());
                    let mut headers = Vec::new();
                    let mut content_length = 0usize;
                    loop {
                        line.clear();
                        std::io::BufRead::read_line(&mut reader, &mut line)
                            .expect("read held request header");
                        let line = line.trim_end();
                        if line.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = value.trim().parse().expect("content length");
                            }
                            headers.push((name.to_string(), value.trim().to_string()));
                        }
                    }
                    let mut body = vec![0; content_length];
                    std::io::Read::read_exact(&mut reader, &mut body).expect("read held request");
                    captured_worker.lock().expect("requests").push((
                        headers,
                        String::from_utf8(body).expect("request body UTF-8"),
                    ));
                    drop(reader);
                    if index == held_index {
                        held_worker.store(true, Ordering::Release);
                        let release = std::sync::Arc::clone(&release_worker);
                        let stopping = std::sync::Arc::clone(&stopping_worker);
                        holder = Some(std::thread::spawn(move || {
                            for _ in 0..500 {
                                if release.load(Ordering::Acquire)
                                    || stopping.load(Ordering::Acquire)
                                {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            if !stopping.load(Ordering::Acquire) {
                                let _ = stream.write_all(response.as_bytes());
                                let _ = stream.flush();
                            }
                        }));
                    } else {
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                }
                if let Some(holder) = holder {
                    let _ = holder.join();
                }
            });
            Self {
                server: ScriptedHttpServer {
                    addr,
                    captured,
                    request_lines,
                    stopping,
                    handle: Some(handle),
                },
                held,
                release,
            }
        }
    }

    impl Drop for HeldHttpResponseServer {
        fn drop(&mut self) {
            // Release before ScriptedHttpServer stops/joins the accept thread.
            self.release.store(true, Ordering::Release);
        }
    }

    /// Returns headers immediately, then drip-feeds a chunked body. This
    /// catches accidental body-idle semantics where a lifecycle operation is
    /// required to have an absolute deadline or ignore a non-semantic body.
    struct DripBodyHttpServer {
        addr: std::net::SocketAddr,
        request_received: std::sync::Arc<AtomicBool>,
        accepted: std::sync::Arc<AtomicU64>,
        stopping: std::sync::Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl DripBodyHttpServer {
        fn start(status: u16, reason: &'static str) -> Self {
            let listener =
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind drip http server");
            let addr = listener.local_addr().expect("listener addr");
            let request_received = std::sync::Arc::new(AtomicBool::new(false));
            let request_received_for_thread = std::sync::Arc::clone(&request_received);
            let accepted = std::sync::Arc::new(AtomicU64::new(0));
            let accepted_for_thread = std::sync::Arc::clone(&accepted);
            let stopping = std::sync::Arc::new(AtomicBool::new(false));
            let stopping_for_thread = std::sync::Arc::clone(&stopping);
            let handle = std::thread::spawn(move || {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                if stopping_for_thread.load(Ordering::SeqCst) {
                    return;
                }
                accepted_for_thread.fetch_add(1, Ordering::AcqRel);
                stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
                let mut reader =
                    std::io::BufReader::new(stream.try_clone().expect("clone drip request stream"));
                loop {
                    let mut line = String::new();
                    match std::io::BufRead::read_line(&mut reader, &mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if line.trim_end().is_empty() => break,
                        Ok(_) => {}
                    }
                }
                request_received_for_thread.store(true, Ordering::Release);
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: text/plain\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n"
                );
                if stream.write_all(head.as_bytes()).is_ok() && stream.flush().is_ok() {
                    for _ in 0..200 {
                        if stopping_for_thread.load(Ordering::Acquire) {
                            break;
                        }
                        if stream.write_all(b"1\r\nx\r\n").is_err() || stream.flush().is_err() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    let _ = stream.write_all(b"0\r\n\r\n");
                    let _ = stream.flush();
                }
                drop(stream);

                // Keep the listening socket briefly available so a mistaken
                // initialize cancellation notification becomes observable as
                // a second HTTP connection.
                listener.set_nonblocking(true).ok();
                for _ in 0..50 {
                    if stopping_for_thread.load(Ordering::Acquire) {
                        break;
                    }
                    match listener.accept() {
                        Ok((_stream, _)) => {
                            if stopping_for_thread.load(Ordering::SeqCst) {
                                break;
                            }
                            accepted_for_thread.fetch_add(1, Ordering::AcqRel);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                request_received,
                accepted,
                stopping,
                handle: Some(handle),
            }
        }

        fn url(&self) -> String {
            format!("http://{}/mcp", self.addr)
        }

        fn finish(mut self) -> u64 {
            // If the client failed before the server ever accepted a request,
            // wake the blocking accept so finish() returns 0 cleanly instead
            // of hanging until the test harness times out.
            if !self.request_received.load(Ordering::Acquire) {
                for _ in 0..20 {
                    if self.request_received.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !self.request_received.load(Ordering::Acquire) {
                    self.stopping.store(true, Ordering::SeqCst);
                    let _ = std::net::TcpStream::connect(self.addr);
                }
            }
            if let Some(handle) = self.handle.take() {
                handle.join().expect("join drip http server");
            }
            self.accepted.load(Ordering::Acquire)
        }
    }

    impl Drop for DripBodyHttpServer {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                if !handle.is_finished() {
                    let _ = std::net::TcpStream::connect(self.addr);
                }
                let _ = handle.join();
            }
        }
    }

    struct ControlledInitializeHttpServer {
        addr: std::net::SocketAddr,
        request_received: std::sync::Arc<AtomicBool>,
        release_headers: std::sync::Arc<AtomicBool>,
        headers_sent: std::sync::Arc<AtomicBool>,
        release_body: std::sync::Arc<AtomicBool>,
        delete_count: std::sync::Arc<AtomicU64>,
        shutdown: std::sync::Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl ControlledInitializeHttpServer {
        #[allow(clippy::too_many_lines)]
        fn start() -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")
                .expect("bind controlled initialize server");
            let addr = listener.local_addr().expect("listener addr");
            let request_received = std::sync::Arc::new(AtomicBool::new(false));
            let request_received_for_thread = std::sync::Arc::clone(&request_received);
            let release_headers = std::sync::Arc::new(AtomicBool::new(false));
            let release_headers_for_thread = std::sync::Arc::clone(&release_headers);
            let headers_sent = std::sync::Arc::new(AtomicBool::new(false));
            let headers_sent_for_thread = std::sync::Arc::clone(&headers_sent);
            let release_body = std::sync::Arc::new(AtomicBool::new(false));
            let release_body_for_thread = std::sync::Arc::clone(&release_body);
            let delete_count = std::sync::Arc::new(AtomicU64::new(0));
            let delete_count_for_thread = std::sync::Arc::clone(&delete_count);
            let shutdown = std::sync::Arc::new(AtomicBool::new(false));
            let shutdown_for_thread = std::sync::Arc::clone(&shutdown);
            let handle = std::thread::spawn(move || {
                let read_request = |stream: &mut std::net::TcpStream| {
                    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                    let mut reader =
                        std::io::BufReader::new(stream.try_clone().expect("clone request stream"));
                    let mut request_line = String::new();
                    std::io::BufRead::read_line(&mut reader, &mut request_line)
                        .expect("read request line");
                    let mut headers = Vec::new();
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        std::io::BufRead::read_line(&mut reader, &mut line)
                            .expect("read request header");
                        let trimmed = line.trim_end();
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = trimmed.split_once(':') {
                            let name = name.trim().to_string();
                            let value = value.trim().to_string();
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = value.parse().unwrap_or(0);
                            }
                            headers.push((name, value));
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    if content_length > 0 {
                        std::io::Read::read_exact(&mut reader, &mut body)
                            .expect("read request body");
                    }
                    (request_line.trim_end().to_string(), headers, body)
                };

                let Ok((mut initialize, _)) = listener.accept() else {
                    return;
                };
                if shutdown_for_thread.load(Ordering::SeqCst) {
                    return;
                }
                let (_, _, body) = read_request(&mut initialize);
                let request_id = serde_json::from_slice::<Value>(&body)
                    .expect("initialize JSON")
                    .get("id")
                    .and_then(Value::as_u64)
                    .expect("initialize request id");
                request_received_for_thread.store(true, Ordering::Release);
                for _ in 0..500 {
                    if release_headers_for_thread.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let response_body = format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{request_id},\"result\":{}}}",
                    initialize_success_body()
                );
                let response_headers = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nmcp-session-id: sid-close-race\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
                    response_body.len()
                );
                initialize
                    .write_all(response_headers.as_bytes())
                    .expect("write initialize response headers");
                initialize
                    .flush()
                    .expect("flush initialize response headers");
                headers_sent_for_thread.store(true, Ordering::Release);

                listener
                    .set_nonblocking(true)
                    .expect("set cleanup accept nonblocking");
                let mut body_sent = false;
                let mut shutdown_ticks = 0u16;
                for _ in 0..2_000 {
                    if !body_sent && release_body_for_thread.load(Ordering::Acquire) {
                        let _ = initialize.write_all(response_body.as_bytes());
                        let _ = initialize.flush();
                        body_sent = true;
                    }
                    match listener.accept() {
                        Ok((mut delete, _)) => {
                            let (request_line, headers, _) = read_request(&mut delete);
                            if request_line == "DELETE /mcp HTTP/1.1"
                                && headers.iter().any(|(name, value)| {
                                    name.eq_ignore_ascii_case("Mcp-Session-Id")
                                        && value == "sid-close-race"
                                })
                                && headers.iter().any(|(name, value)| {
                                    name.eq_ignore_ascii_case("Mcp-Protocol-Version")
                                        && value == MCP_PROTOCOL_VERSION
                                })
                            {
                                delete_count_for_thread.fetch_add(1, Ordering::AcqRel);
                            }
                            let _ = delete.write_all(http_empty(204, "No Content").as_bytes());
                            let _ = delete.flush();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                    if shutdown_for_thread.load(Ordering::Acquire) {
                        shutdown_ticks += 1;
                        if shutdown_ticks >= 40 {
                            break;
                        }
                    }
                }
            });
            Self {
                addr,
                request_received,
                release_headers,
                headers_sent,
                release_body,
                delete_count,
                shutdown,
                handle: Some(handle),
            }
        }

        fn url(&self) -> String {
            format!("http://{}/mcp", self.addr)
        }

        fn delete_count(&self) -> u64 {
            self.delete_count.load(Ordering::Acquire)
        }
    }

    impl Drop for ControlledInitializeHttpServer {
        fn drop(&mut self) {
            self.release_headers.store(true, Ordering::Release);
            self.release_body.store(true, Ordering::Release);
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                if !handle.is_finished() && !self.request_received.load(Ordering::Acquire) {
                    let _ = std::net::TcpStream::connect(self.addr);
                }
                let _ = handle.join();
            }
        }
    }

    struct CancellationHttpServer {
        addr: std::net::SocketAddr,
        captured: CapturedRequests,
        slow_started: std::sync::Arc<AtomicBool>,
        cancellation_received: std::sync::Arc<AtomicBool>,
        stopping: std::sync::Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl CancellationHttpServer {
        #[allow(clippy::too_many_lines)]
        fn start() -> Self {
            let listener =
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind cancellation server");
            let addr = listener.local_addr().expect("listener addr");
            let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured_for_thread = std::sync::Arc::clone(&captured);
            let slow_started = std::sync::Arc::new(AtomicBool::new(false));
            let slow_started_for_thread = std::sync::Arc::clone(&slow_started);
            let cancellation_received = std::sync::Arc::new(AtomicBool::new(false));
            let cancellation_for_thread = std::sync::Arc::clone(&cancellation_received);
            let stopping = std::sync::Arc::new(AtomicBool::new(false));
            let stopping_for_thread = std::sync::Arc::clone(&stopping);
            let handle = std::thread::spawn(move || {
                let capture = |stream: &mut std::net::TcpStream| {
                    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                    let mut reader =
                        std::io::BufReader::new(stream.try_clone().expect("clone stream"));
                    let mut request_line = String::new();
                    std::io::BufRead::read_line(&mut reader, &mut request_line)
                        .expect("read request line");
                    let mut headers = Vec::new();
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        std::io::BufRead::read_line(&mut reader, &mut line)
                            .expect("read request header");
                        let trimmed = line.trim_end();
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = trimmed.split_once(':') {
                            let name = name.trim().to_string();
                            let value = value.trim().to_string();
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = value.parse().unwrap_or(0);
                            }
                            headers.push((name, value));
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    if content_length > 0 {
                        std::io::Read::read_exact(&mut reader, &mut body).expect("read body");
                    }
                    (headers, String::from_utf8_lossy(&body).to_string())
                };

                let Ok((mut initialize, _)) = listener.accept() else {
                    return;
                };
                if stopping_for_thread.load(Ordering::SeqCst) {
                    return;
                }
                let initialize_request = capture(&mut initialize);
                let initialize_id = serde_json::from_str::<Value>(&initialize_request.1)
                    .ok()
                    .and_then(|frame| frame.get("id").and_then(Value::as_u64))
                    .unwrap_or(1);
                captured_for_thread
                    .lock()
                    .expect("capture initialize")
                    .push(initialize_request);
                let response = http_ok_with_session(
                    &initialize_id.to_string(),
                    initialize_success_body(),
                    "sid-cancel",
                );
                initialize
                    .write_all(response.as_bytes())
                    .expect("write initialize response");
                initialize.flush().expect("flush initialize response");
                drop(initialize);

                let Ok((mut slow, _)) = listener.accept() else {
                    return;
                };
                if stopping_for_thread.load(Ordering::SeqCst) {
                    return;
                }
                let slow_request = capture(&mut slow);
                captured_for_thread
                    .lock()
                    .expect("capture slow request")
                    .push(slow_request);
                slow.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n",
                )
                .expect("write slow response head");
                slow.flush().expect("flush slow response head");
                slow_started_for_thread.store(true, Ordering::Release);
                let cancellation_for_holder = std::sync::Arc::clone(&cancellation_for_thread);
                let stopping_for_holder = std::sync::Arc::clone(&stopping_for_thread);
                let holder = std::thread::spawn(move || {
                    for _ in 0..500 {
                        if cancellation_for_holder.load(Ordering::Acquire)
                            || stopping_for_holder.load(Ordering::Acquire)
                        {
                            break;
                        }
                        // Keep producing legal SSE comment bytes. An idle-only
                        // timeout would be postponed forever by this activity;
                        // the MCP request's absolute deadline must still fire.
                        if slow.write_all(b"2\r\n:\n\r\n").is_err() || slow.flush().is_err() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    drop(slow);
                });

                listener
                    .set_nonblocking(true)
                    .expect("set cancellation accept nonblocking");
                let mut cancellation = None;
                for _ in 0..500 {
                    if stopping_for_thread.load(Ordering::Acquire) {
                        break;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if stopping_for_thread.load(Ordering::SeqCst) {
                                break;
                            }
                            cancellation = Some(stream);
                            break;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                if let Some(mut cancellation) = cancellation {
                    let cancellation_request = capture(&mut cancellation);
                    captured_for_thread
                        .lock()
                        .expect("capture cancellation")
                        .push(cancellation_request);
                    cancellation
                        .write_all(http_empty(202, "Accepted").as_bytes())
                        .expect("write cancellation response");
                    cancellation.flush().expect("flush cancellation response");
                    cancellation_for_thread.store(true, Ordering::Release);
                }
                let _ = holder.join();
            });
            Self {
                addr,
                captured,
                slow_started,
                cancellation_received,
                stopping,
                handle: Some(handle),
            }
        }

        fn url(&self) -> String {
            format!("http://{}/mcp", self.addr)
        }

        fn captured(&self) -> Vec<(Vec<(String, String)>, String)> {
            self.captured.lock().expect("capture lock").clone()
        }
    }

    impl Drop for CancellationHttpServer {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                if !handle.is_finished() {
                    let _ = std::net::TcpStream::connect(self.addr);
                }
                let _ = handle.join();
            }
        }
    }

    // Ownership is part of the call contract here.
    #[allow(clippy::needless_pass_by_value)]
    fn http_ok_with_session(
        id_placeholder: &str,
        body: serde_json::Value,
        session: &str,
    ) -> String {
        let body = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id_placeholder},\"result\":{body}}}");
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nmcp-session-id: {session}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    // Ownership is part of the call contract here.
    #[allow(clippy::needless_pass_by_value)]
    fn http_ok_plain(id_placeholder: &str, body: serde_json::Value) -> String {
        let body = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id_placeholder},\"result\":{body}}}");
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn http_empty(status: u16, reason: &str) -> String {
        format!("HTTP/1.1 {status} {reason}\r\nconnection: close\r\ncontent-length: 0\r\n\r\n")
    }

    fn http_event_stream(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn http_chunked_event_stream(first_chunk: &str, tail: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{first_chunk}\r\n{tail}",
            first_chunk.len()
        )
    }

    async fn wait_for_requests(server: &ScriptedHttpServer, expected: usize) {
        for _ in 0..200 {
            if server.captured().len() >= expected {
                return;
            }
            asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(10)).await;
        }
        panic!(
            "timed out waiting for {expected} requests; captured {:?}",
            server.request_lines()
        );
    }

    async fn wait_for_flag(flag: &AtomicBool, description: &str) {
        for _ in 0..300 {
            if flag.load(Ordering::Acquire) {
                return;
            }
            asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {description}");
    }

    fn initialize_success_body() -> serde_json::Value {
        serde_json::json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "serverInfo": {"name": "fixture", "version": "0.0.1"}
        })
    }

    fn http_error_response(error: &Value, sse: bool) -> String {
        let body = format!("{{\"jsonrpc\":\"2.0\",\"id\":__ECHO_ID__,\"error\":{error}}}");
        if sse {
            http_event_stream(&format!("data: {body}\n\n"))
        } else {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
        }
    }

    fn native_http_context_manager(
        root: &Path,
        server: &ScriptedHttpServer,
    ) -> std::sync::Arc<crate::mcp::McpManager> {
        use crate::mcp::{ConfiguredServer, McpDiscovery, McpManager, Provenance};

        std::sync::Arc::new(McpManager::new(
            root,
            root,
            McpDiscovery {
                servers: vec![ConfiguredServer {
                    name: "context-only".to_string(),
                    command: None,
                    args: Vec::new(),
                    env: Vec::new(),
                    url: Some(server.url()),
                    headers: Vec::new(),
                    oauth: None,
                    transport_hint: Some("http".to_string()),
                    enabled: true,
                    cwd: None,
                    timeout_ms: Some(5000),
                    provenance: Provenance::ProjectPi,
                    source_file: root.join("mcp.json"),
                }],
                warnings: Vec::new(),
            },
        ))
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn streamable_http_resource_and_prompt_only_servers_reach_mounted_context_tools() {
        for sse in [false, true] {
            for capability in ["resources", "prompts", "both"] {
                let mut initialize = initialize_success_body();
                let mut operations = Vec::new();
                if capability != "prompts" {
                    initialize["capabilities"]["resources"] = serde_json::json!({});
                    operations.push((
                        "resources/list",
                        serde_json::json!({"action":"list_resources"}),
                        serde_json::json!({"resources":[{
                            "name":"Database schema", "uri":"db://schema?revision=2"
                        }]}),
                        "Database schema",
                    ));
                    operations.push((
                        "resources/read",
                        serde_json::json!({"action":"read_resource", "uri":"db://schema?revision=2"}),
                        serde_json::json!({"contents":[{
                            "uri":"db://schema?revision=2", "text":"schema-v2"
                        }]}),
                        "schema-v2",
                    ));
                }
                if capability != "resources" {
                    initialize["capabilities"]["prompts"] = serde_json::json!({});
                    operations.push((
                        "prompts/list",
                        serde_json::json!({"action":"list_prompts"}),
                        serde_json::json!({"prompts":[{
                            "name":"review", "description":"Review a schema",
                            "arguments":[{"name":"schema", "required":true}]
                        }]}),
                        "Review a schema",
                    ));
                    operations.push((
                        "prompts/get",
                        serde_json::json!({"action":"get_prompt", "name":"review", "arguments":{"schema":"v2"}}),
                        serde_json::json!({"messages":[{
                            "role":"user", "content":{"type":"text", "text":"Review schema-v2"}
                        }]}),
                        "Review schema-v2",
                    ));
                }
                let mut responses = vec![
                    http_ok_with_session("__ECHO_ID__", initialize, "context-session"),
                    http_empty(202, "Accepted"),
                    http_empty(405, "Method Not Allowed"),
                    http_error_response(
                        &serde_json::json!({"code":-32601, "message":"This server has no tools"}),
                        sse,
                    ),
                ];
                for (_, _, result, _) in &operations {
                    // ubs:ignore[rust.collections.clone-in-loop] At most four fixture responses; retain operations for the wire assertions below.
                    responses.push(http_ok_plain("__ECHO_ID__", result.clone()));
                }
                responses.push(http_empty(204, "No Content"));
                let server = ScriptedHttpServer::start(responses);
                let root = tempfile::tempdir().expect("workspace");
                let manager = native_http_context_manager(root.path(), &server);
                runtime_for_tests().block_on(async {
                    assert!(
                        manager
                            .trust("context-only")
                            .await
                            .expect("context-only server admitted")
                            .is_empty(),
                        "a missing tools method must publish an empty tool catalog"
                    );
                    assert_eq!(manager.list()[0].health, "ready (0 tools)");
                    let tools = crate::mcp::mount_tools(&manager);
                    assert_eq!(tools.len(), 1, "the native context tool must be mounted");
                    for (method, input, _, expected_text) in &operations {
                        let output = tools[0]
                            .execute(method, input.clone(), None)
                            .await
                            .expect("context workflow");
                        assert!(!output.is_error, "{capability}, SSE={sse}, {method}");
                        assert!(
                            output.content.iter().any(|block| {
                                matches!(block, crate::model::ContentBlock::Text(text)
                                if text.text.contains(*expected_text))
                            }),
                            "{capability}, SSE={sse}, {method}: missing result"
                        );
                    }
                    assert_eq!(manager.list()[0].health, "ready (0 tools)");
                    assert_eq!(manager.shutdown_all().await, vec!["context-only"]);
                });
                let captured = server.captured();
                let frames: Vec<Value> = captured
                    .iter()
                    .filter(|(_, body)| !body.is_empty())
                    .map(|(_, body)| serde_json::from_str(body).expect("wire frame"))
                    .collect();
                let mut expected_methods =
                    vec!["initialize", "notifications/initialized", "tools/list"];
                expected_methods.extend(operations.iter().map(|(method, _, _, _)| *method));
                let methods: Vec<_> = frames
                    .iter()
                    .map(|frame| frame["method"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    methods, expected_methods,
                    "no retry, reinitialize, or tool execution"
                );
                assert_eq!(
                    captured.len(),
                    expected_methods.len() + 2,
                    "one GET and one DELETE"
                );
                assert!(server.request_lines()[2].starts_with("GET "));
                assert!(
                    server
                        .request_lines()
                        .last()
                        .unwrap()
                        .starts_with("DELETE ")
                );
                for (headers, _) in &captured[1..] {
                    assert!(
                        headers
                            .iter()
                            .any(|(name, value)| name.eq_ignore_ascii_case("Mcp-Session-Id")
                                && value == "context-session")
                    );
                    assert!(headers.iter().any(|(name, value)| {
                        name.eq_ignore_ascii_case("MCP-Protocol-Version")
                            && value == MCP_PROTOCOL_VERSION
                    }));
                }
                for frame in &frames {
                    match frame["method"].as_str().unwrap() {
                        "resources/read" => assert_eq!(
                            frame["params"],
                            serde_json::json!({"uri":"db://schema?revision=2"})
                        ),
                        "prompts/get" => assert_eq!(
                            frame["params"],
                            serde_json::json!({"name":"review", "arguments":{"schema":"v2"}})
                        ),
                        _ => {}
                    }
                }
            }
        }
    }

    fn assert_native_http_catalog_refused(
        error: &Value,
        sse: bool,
        later_page: bool,
        expected: &str,
    ) {
        let mut initialize = initialize_success_body();
        initialize["capabilities"] = serde_json::json!({"resources":{}, "prompts":{}});
        let mut responses = vec![
            http_ok_with_session("__ECHO_ID__", initialize, "context-session"),
            http_empty(202, "Accepted"),
            http_empty(405, "Method Not Allowed"),
        ];
        if later_page {
            responses.push(http_ok_plain(
                "__ECHO_ID__",
                serde_json::json!({
                    "tools":[{"name":"unpublished", "inputSchema":{"type":"object"}}],
                    "nextCursor":"next"
                }),
            ));
        }
        responses.push(http_error_response(error, sse));
        let server = ScriptedHttpServer::start(responses);
        let root = tempfile::tempdir().expect("workspace");
        let manager = native_http_context_manager(root.path(), &server);
        runtime_for_tests().block_on(async {
            let failure = manager
                .trust("context-only")
                .await
                .expect_err("catalog must fail");
            assert!(
                failure.to_string().contains(expected),
                "SSE={sse}, error={error}: {failure}"
            );
            assert!(
                manager.mounted_tool_metas().is_empty(),
                "no partial catalog may be published"
            );
            assert!(manager.list()[0].health.starts_with("unhealthy"));
            assert!(
                manager.shutdown_all().await.is_empty(),
                "failed connection already retired"
            );
        });
        let captured = server.captured();
        assert_eq!(
            captured.len(),
            if later_page { 5 } else { 4 },
            "no replay or reconnect"
        );
        let frames: Vec<Value> = captured
            .iter()
            .filter(|(_, body)| !body.is_empty())
            .map(|(_, body)| serde_json::from_str(body).expect("wire frame"))
            .collect();
        let methods: Vec<_> = frames
            .iter()
            .map(|frame| frame["method"].as_str().unwrap())
            .collect();
        let mut expected_methods = vec!["initialize", "notifications/initialized", "tools/list"];
        if later_page {
            expected_methods.push("tools/list");
            assert_eq!(
                frames.last().unwrap()["params"],
                serde_json::json!({"cursor":"next"})
            );
        }
        assert_eq!(methods, expected_methods);
    }

    #[test]
    fn streamable_http_preserves_error_codes_without_classifying_quoted_method_not_found() {
        for sse in [false, true] {
            for code in [
                serde_json::json!(-32600),
                serde_json::json!(-326010),
                serde_json::json!(32601),
                serde_json::json!(u64::MAX),
            ] {
                assert_native_http_catalog_refused(
                    &serde_json::json!({"code":code, "message":"server error -32601: quoted method not found"}),
                    sse,
                    false,
                    &format!("[MCP_SERVER_ERROR] server error {code}:"),
                );
            }
        }
    }

    #[test]
    fn streamable_http_malformed_error_objects_do_not_admit_context_only_servers() {
        for sse in [false, true] {
            for error in [
                serde_json::json!(null),
                serde_json::json!([]),
                serde_json::json!({"code":"-32601", "message":"no tools"}),
                serde_json::json!({"code":-32601.0, "message":"no tools"}),
                serde_json::json!({"code":true, "message":"no tools"}),
                serde_json::json!({"code":-32601, "message":42}),
                serde_json::json!({"code":-32601}),
                serde_json::json!({"message":"server error -32601: no tools"}),
            ] {
                assert_native_http_catalog_refused(&error, sse, false, "[MCP_PROTOCOL]");
            }
        }
    }

    #[test]
    fn streamable_http_method_not_found_on_later_page_never_publishes_partial_tools() {
        for sse in [false, true] {
            assert_native_http_catalog_refused(
                &serde_json::json!({"code":-32601, "message":"catalog disappeared"}),
                sse,
                true,
                "[MCP_SERVER_ERROR] server error -32601:",
            );
        }
    }

    #[test]
    fn initialize_validation_accepts_supported_revisions_and_rejects_malformed_results() {
        assert_eq!(MCP_PROTOCOL_VERSION, "2025-11-25");
        for version in ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"] {
            let mut result = initialize_success_body();
            result["protocolVersion"] = serde_json::json!(version);
            assert_eq!(
                validate_initialize_result(&result).expect("supported"),
                version
            );
        }
        for result in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"protocolVersion":"2024-10-07","capabilities":{},"serverInfo":{"name":"unsupported","version":"1"}}),
            serde_json::json!({"protocolVersion":"2099-01-01","capabilities":{},"serverInfo":{"name":"future","version":"1"}}),
            serde_json::json!({"protocolVersion":"2025-11-25\r\nInjected: yes","capabilities":{},"serverInfo":{"name":"bad","version":"1"}}),
            serde_json::json!({"protocolVersion":"2025-11-25","capabilities":[],"serverInfo":{"name":"bad","version":"1"}}),
            serde_json::json!({"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"bad"}}),
        ] {
            let error = validate_initialize_result(&result).expect_err("invalid handshake");
            assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
        }
    }

    #[test]
    fn roots_are_immutable_canonical_file_uris_and_ignore_server_selected_paths() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("project #1 % with spaces");
        let other = temp.path().join("other");
        std::fs::create_dir(&workspace).expect("workspace");
        std::fs::create_dir(&other).expect("other workspace");
        let roots = ClientRoots::default();
        assert_eq!(
            roots.capabilities(),
            serde_json::json!({"tasks":{},"elicitation":{"form":{},"url":{}},"sampling":{}})
        );
        assert_eq!(
            roots.response("roots/list", &serde_json::json!(1))["error"]["code"],
            -32601
        );
        roots.configure(&workspace).expect("select workspace");
        roots
            .configure(&workspace)
            .expect("same workspace is idempotent");
        assert!(
            roots.configure(&other).is_err(),
            "scope cannot expand in place"
        );
        assert_eq!(
            roots.capabilities(),
            serde_json::json!({"roots":{"listChanged":false},"tasks":{},"elicitation":{"form":{},"url":{}},"sampling":{}})
        );

        let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel(1);
        let pending = Mutex::new(HashMap::new());
        route_stdio_message(
            &serde_json::json!({
                "jsonrpc":"2.0", "id":"roots-probe", "method":"roots/list",
                "params":{"path":"/", "roots":[{"uri":"file:///"}]}
            }),
            &pending,
            &writer_tx,
            &roots,
        )
        .expect("server root request");
        let WriterCommand::Message(encoded) = writer_rx.recv().expect("root response") else {
            panic!("expected root response message");
        };
        let response: Value = serde_json::from_slice(&encoded).expect("root response JSON");
        assert_eq!(response["id"], "roots-probe");
        let listed = response["result"]["roots"].as_array().expect("roots array");
        assert_eq!(listed.len(), 1);
        let uri = url::Url::parse(listed[0]["uri"].as_str().expect("root URI")).expect("file URI");
        assert_eq!(
            uri.to_file_path().expect("native path"),
            workspace.canonicalize().expect("canonical workspace")
        );
        assert!(uri.query().is_none() && uri.fragment().is_none());
    }

    #[test]
    fn roots_reject_files_and_missing_workspaces_without_advertising_capability() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("file");
        std::fs::write(&file, "not a directory").expect("fixture file");
        let roots = ClientRoots::default();
        for path in [file, temp.path().join("missing")] {
            let error = roots.configure(&path).expect_err("invalid workspace");
            assert!(error.to_string().contains("MCP_ROOT_INVALID"), "{error}");
        }
        assert_eq!(
            roots.capabilities(),
            serde_json::json!({"tasks":{},"elicitation":{"form":{},"url":{}},"sampling":{}})
        );
        assert_eq!(
            roots.response("roots/list", &serde_json::json!(1))["error"]["code"],
            -32601
        );
    }

    #[cfg(unix)]
    const STDIO_ROOTS_PEER: &str = r"
import json, sys
handshake = json.loads(sys.argv[1])
observed_initialize = None
roots_reply = None
waiting = None
def emit(frame):
    print(json.dumps(frame), flush=True)
def finish(ident):
    emit({'jsonrpc':'2.0', 'id':ident, 'result':{
        'tools':[], 'initialize':observed_initialize, 'rootsReply':roots_reply}})
for line in sys.stdin:
    frame = json.loads(line)
    method = frame.get('method')
    if method == 'initialize':
        observed_initialize = frame['params']
        emit({'jsonrpc':'2.0', 'id':frame['id'], 'result':handshake})
    elif method == 'notifications/initialized':
        emit({'jsonrpc':'2.0', 'id':'roots-probe', 'method':'roots/list',
              'params':{'path':'/', 'roots':[{'uri':'file:///'}]}})
    elif frame.get('id') == 'roots-probe':
        roots_reply = frame
        if waiting is not None:
            finish(waiting)
            waiting = None
    elif method == 'tools/list':
        if roots_reply is None:
            waiting = frame['id']
        else:
            finish(frame['id'])
";

    #[cfg(unix)]
    #[test]
    fn native_stdio_validates_negotiation_and_answers_workspace_roots() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("project #1");
        let server_cwd = temp.path().join("server");
        std::fs::create_dir(&workspace).expect("workspace");
        std::fs::create_dir(&server_cwd).expect("server cwd");
        let runtime = runtime_for_tests();
        for version in [
            "2025-11-25",
            "2025-06-18",
            "2025-03-26",
            "unsupported",
            "malformed",
        ] {
            let result = if version == "malformed" {
                serde_json::json!({})
            } else {
                serde_json::json!({"protocolVersion":version,"capabilities":{},"serverInfo":{"name":"native-peer","version":"1"}})
            };
            let args = vec![
                "-u".to_string(),
                "-c".to_string(),
                STDIO_ROOTS_PEER.to_string(),
                result.to_string(),
            ];
            let transport = StdioTransport::spawn("python3", &args, &[], &server_cwd)
                .expect("native stdio peer");
            transport
                .configure_workspace_root(&workspace)
                .expect("workspace root");
            runtime.block_on(async {
                let result = transport
                    .request(
                        "initialize",
                        serde_json::json!({
                            "protocolVersion": MCP_PROTOCOL_VERSION,
                            "capabilities": transport.client_capabilities(),
                            "clientInfo":{"name":"test","version":"1"}
                        }),
                        Duration::from_secs(5),
                    )
                    .await;
                if matches!(version, "unsupported" | "malformed") {
                    let error =
                        result.expect_err("invalid native stdio handshake must be rejected");
                    assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
                    assert!(!transport.is_alive(), "invalid peer must be retired");
                    return;
                }
                assert_eq!(
                    result.expect("negotiated revision")["protocolVersion"],
                    version
                );
                transport
                    .notify("notifications/initialized", serde_json::json!({}))
                    .await
                    .expect("initialized");
                let observed = transport
                    .request("tools/list", serde_json::json!({}), Duration::from_secs(5))
                    .await
                    .expect("native root request round trip");
                assert_eq!(observed["initialize"]["protocolVersion"], "2025-11-25");
                assert_eq!(
                    observed["initialize"]["capabilities"],
                    serde_json::json!({"roots":{"listChanged":false},"tasks":{},"elicitation":{"form":{},"url":{}},"sampling":{}})
                );
                let uri = observed["rootsReply"]["result"]["roots"][0]["uri"]
                    .as_str()
                    .expect("workspace URI");
                assert_eq!(
                    url::Url::parse(uri)
                        .expect("file URI")
                        .to_file_path()
                        .expect("native root"),
                    workspace.canonicalize().expect("canonical workspace")
                );
                transport.close().await;
            });
        }
    }

    fn runtime_for_tests() -> asupersync::runtime::Runtime {
        asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime")
    }

    fn task_initialize_success_body() -> Value {
        let mut result = initialize_success_body();
        result["capabilities"]["tasks"] = serde_json::json!({
            "requests": {"tools": {"call": {}}}, "cancel": {},
        });
        result
    }

    #[test]
    fn task_capabilities_expire_with_the_http_session_generation() {
        let transport =
            HttpTransport::new("http://127.0.0.1:1/mcp", Vec::new()).expect("HTTP transport");
        let task_handshake = task_initialize_success_body();
        let initialize = serde_json::json!({"params": {}});
        assert_eq!(transport.task_capabilities(), TaskCapabilities::default());
        transport
            .capture_initialize_state(&task_handshake, Some("task-session".into()), &initialize)
            .expect("task handshake");
        transport
            .record_initialize_result(&task_handshake)
            .expect("same handshake");
        let generation = transport.progress_generation();
        assert_eq!(
            transport.task_capabilities(),
            TaskCapabilities {
                tool_call: true,
                cancel: true,
            }
        );
        transport.expire_session_if_current(generation);
        assert_ne!(transport.progress_generation(), generation);
        assert_eq!(transport.task_capabilities(), TaskCapabilities::default());

        let ordinary_handshake = initialize_success_body();
        transport
            .capture_initialize_state(&ordinary_handshake, Some("replacement".into()), &initialize)
            .expect("replacement handshake");
        transport
            .record_initialize_result(&ordinary_handshake)
            .expect("replacement metadata");
        assert!(transport.record_initialize_result(&task_handshake).is_err());
        transport.expire_session_if_current(generation);
        assert_eq!(
            transport.wire_state().session_id.as_deref(),
            Some("replacement")
        );
        assert_eq!(transport.task_capabilities(), TaskCapabilities::default());
        let replacement_generation = transport.progress_generation();
        assert!(!transport.abort_in_generation(generation));
        assert!(
            transport.is_alive(),
            "an obsolete owner cannot retire replacement"
        );
        assert!(transport.abort_in_generation(replacement_generation));
        assert!(
            transport.abort_in_generation(replacement_generation),
            "the owner must be able to detach its already-dead generation"
        );
    }

    #[test]
    fn queued_http_tool_and_task_requests_cannot_cross_session_generations() {
        for (method, params) in [
            (
                "tools/call",
                serde_json::json!({"name":"sync", "arguments":{}}),
            ),
            (
                "tools/call",
                serde_json::json!({"name":"start", "arguments":{}, "task":{}}),
            ),
            ("tools/list", serde_json::json!({"cursor":"old-page"})),
            ("tasks/get", serde_json::json!({"taskId":"owned"})),
            ("tasks/result", serde_json::json!({"taskId":"owned"})),
        ] {
            let server = ScriptedHttpServer::start(vec![http_ok_plain(
                "__ECHO_ID__",
                serde_json::json!({"ok":true}),
            )]);
            let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
            let handshake = task_initialize_success_body();
            let initialize = serde_json::json!({"params": {}});
            transport
                .capture_initialize_state(&handshake, Some("original".into()), &initialize)
                .expect("original session");
            let generation = transport.progress_generation();
            runtime_for_tests().block_on(async {
                let owner = crate::agent_cx::AgentCx::for_current_or_request();
                let lane = asupersync::sync::OwnedMutexGuard::lock(
                    std::sync::Arc::clone(&transport.lane),
                    owner.cx(),
                )
                .await
                .expect("hold the lane");
                let dispatch = std::sync::Arc::new(RequestDispatch::new());
                let mut queued = Box::pin(transport.request_in_task_generation(
                    method,
                    params,
                    Duration::from_secs(2),
                    std::sync::Arc::clone(&dispatch),
                    generation,
                ));
                assert!(futures::poll!(queued.as_mut()).is_pending());
                // The preceding lane owner finishes renewal while this call
                // is already queued with its original catalog/task identity.
                transport
                    .capture_initialize_state(&handshake, Some("replacement".into()), &initialize)
                    .expect("replacement session");
                drop(lane);
                let error = queued.await.expect_err("obsolete admission must fail");
                assert!(
                    error.to_string().contains("MCP_DELIVERY_INDETERMINATE"),
                    "{error}"
                );
                assert!(
                    dispatch.revoke_unsent(),
                    "{method}: obsolete request was claimed"
                );
                assert!(
                    server.captured().is_empty(),
                    "{method}: obsolete request was sent"
                );
                assert!(
                    transport.is_alive(),
                    "{method}: preserve healthy replacement"
                );

                let result = transport
                    .request_in_task_generation(
                        "tools/list",
                        serde_json::json!({}),
                        Duration::from_secs(2),
                        std::sync::Arc::new(RequestDispatch::new()),
                        transport.progress_generation(),
                    )
                    .await
                    .expect("fresh generation remains usable");
                assert_eq!(result, serde_json::json!({"ok":true}));
            });
            let requests = server.captured();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].0.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("Mcp-Session-Id") && value == "replacement"
            }));
        }
    }

    #[test]
    fn streamable_http_task_operations_never_renew_or_replay_into_another_session() {
        for (method, params) in [
            (
                "tools/call",
                serde_json::json!({"name":"start", "arguments":{}, "task":{}}),
            ),
            ("tasks/get", serde_json::json!({"taskId":"owned"})),
            ("tasks/result", serde_json::json!({"taskId":"owned"})),
            ("tasks/cancel", serde_json::json!({"taskId":"owned"})),
        ] {
            let server = ScriptedHttpServer::start(vec![
                http_ok_with_session(
                    "__ECHO_ID__",
                    task_initialize_success_body(),
                    "task-session",
                ),
                http_empty(404, "Not Found"),
                // A mutated renewal path would complete and dispatch the
                // operation again, making the request-count assertion fail.
                http_ok_with_session("__ECHO_ID__", task_initialize_success_body(), "replacement"),
                http_empty(202, "Accepted"),
                http_ok_plain("__ECHO_ID__", serde_json::json!({"content":[]})),
            ]);
            let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
            runtime_for_tests().block_on(async {
                transport
                    .request("initialize", serde_json::json!({}), Duration::from_secs(2))
                    .await
                    .expect("initialize");
                let error = transport
                    .request(method, params, Duration::from_secs(2))
                    .await
                    .expect_err("task session expiry");
                assert!(is_session_expired(&error), "{method}: {error}");
            });
            assert!(
                !transport.is_alive(),
                "{method}: expired task transport is retired"
            );
            let requests = server.captured();
            assert_eq!(requests.len(), 2, "{method}: no renewal or replay");
            let sent: Value = serde_json::from_str(&requests[1].1).expect("request");
            assert_eq!(sent["method"], method);
            assert_eq!(transport.task_capabilities(), TaskCapabilities::default());
        }
    }

    #[test]
    fn generation_bound_http_calls_never_replay_catalog_authority_after_expiry() {
        for (method, params) in [
            (
                "tools/call",
                serde_json::json!({"name":"sync", "arguments":{}}),
            ),
            ("tools/list", serde_json::json!({"cursor":"admitted-page"})),
        ] {
            let server = ScriptedHttpServer::start(vec![
                http_empty(404, "Not Found"),
                http_ok_with_session("__ECHO_ID__", initialize_success_body(), "replacement"),
                http_empty(202, "Accepted"),
                http_ok_plain("__ECHO_ID__", serde_json::json!({"content":[]})),
            ]);
            let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
            transport
                .capture_initialize_state(
                    &initialize_success_body(),
                    Some("original".into()),
                    &serde_json::json!({"params":{}}),
                )
                .expect("original session");
            let dispatch = std::sync::Arc::new(RequestDispatch::new());
            let error = runtime_for_tests()
                .block_on(transport.request_in_task_generation(
                    method,
                    params,
                    Duration::from_secs(2),
                    std::sync::Arc::clone(&dispatch),
                    transport.progress_generation(),
                ))
                .expect_err("expired authority cannot be replayed");
            assert!(is_session_expired(&error), "{method}: {error}");
            assert!(dispatch.is_claimed());
            assert!(!transport.is_alive());
            let requests = server.captured();
            assert_eq!(requests.len(), 1, "{method}: no renewal or replay");
            let frame: Value = serde_json::from_str(&requests[0].1).expect("request frame");
            assert_eq!(frame["method"], method);
        }
    }

    #[test]
    fn task_cancellation_uses_the_captured_http_session_after_replacement_and_abort() {
        let server = ScriptedHttpServer::start(vec![http_ok_plain(
            "__ECHO_ID__",
            serde_json::json!({"taskId":"owned", "status":"cancelled"}),
        )]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        let handshake = task_initialize_success_body();
        let initialize = serde_json::json!({"params": {}});
        transport
            .capture_initialize_state(&handshake, Some("original".into()), &initialize)
            .expect("original session");
        let generation = transport.progress_generation();
        let runtime = runtime_for_tests();
        let owner = crate::agent_cx::AgentCx::from_cx(
            runtime.request_cx_with_budget(asupersync::Budget::new()),
        );
        runtime.block_on(owner.with_current(async {
            // An attenuated caller cannot enqueue cleanup using the runtime's
            // more powerful ambient context.
            {
                let _restricted = owner
                    .cx()
                    .restrict::<asupersync::cx::cap::None>()
                    .set_current_restricted();
                transport.cancel_task("forbidden", generation);
            }
            transport.cancel_task("wrong-generation", generation.wrapping_add(1));
            transport.cancel_task("owned", generation);
            // No await separates dispatch capture from replacement. The
            // scheduled cleanup must retain original wire state, not fetch it
            // from the transport when it first runs.
            transport
                .capture_initialize_state(&handshake, Some("replacement".into()), &initialize)
                .expect("replacement session");
            transport.cancel_task("stale", generation);
            transport.abort();
            wait_for_requests(&server, 1).await;
        }));
        let requests = server.captured();
        assert_eq!(requests.len(), 1);
        let cancellation: Value = serde_json::from_str(&requests[0].1).expect("task cancel frame");
        assert_eq!(cancellation["method"], "tasks/cancel");
        assert_eq!(
            cancellation["params"],
            serde_json::json!({"taskId":"owned"})
        );
        assert!(
            cancellation["id"].is_number(),
            "cancellation is a request, not a notification"
        );
        assert!(requests[0].0.iter().any(
            |(name, value)| name.eq_ignore_ascii_case("Mcp-Session-Id") && value == "original"
        ));
    }

    #[test]
    fn task_creation_does_not_use_request_id_cancellation() {
        let server = CancellationHttpServer::start();
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        runtime_for_tests().block_on(async {
            transport
                .request("initialize", serde_json::json!({}), Duration::from_secs(2))
                .await
                .expect("initialize");
            let error = transport
                .request(
                    "tools/call",
                    serde_json::json!({"name":"slow", "arguments":{}, "task":{}}),
                    Duration::from_millis(250),
                )
                .await
                .expect_err("unacknowledged task creation times out");
            assert!(error.to_string().contains("MCP_TRANSPORT_IO"), "{error}");
        });
        assert!(!transport.is_alive());
        assert_eq!(
            server.captured().len(),
            2,
            "only initialize and original call are sent"
        );
        assert!(!server.cancellation_received.load(Ordering::Acquire));
    }

    /// HTTP 202 is a notification-only status: a JSON-RPC request receiving
    /// it must fail closed (bd-zz6yo).
    #[test]
    fn streamable_http_rejects_202_for_requests() {
        let server = ScriptedHttpServer::start(vec![
            "HTTP/1.1 202 Accepted\r\nconnection: close\r\ncontent-length: 0\r\n\r\n".to_string(),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        let runtime = runtime_for_tests();
        let error = runtime
            .block_on(transport.request(
                "tools/list",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect_err("202 must reject a JSON-RPC request");
        assert!(
            error.to_string().contains("202 cannot acknowledge"),
            "{error}"
        );
    }

    /// Notifications REQUIRE 202-with-empty-body; a 202 carrying a body
    /// violates the contract, while an empty 202 resolves (bd-zz6yo).
    #[test]
    fn streamable_http_notification_202_body_rules() {
        let with_body = ScriptedHttpServer::start(vec![
            "HTTP/1.1 202 Accepted\r\nconnection: close\r\ncontent-length: 1\r\n\r\nx".to_string(),
        ]);
        let transport = HttpTransport::new(&with_body.url(), Vec::new()).expect("transport");
        let runtime = runtime_for_tests();
        let error = runtime
            .block_on(transport.notify("notifications/initialized", serde_json::json!({})))
            .expect_err("202 with a body must violate the notification contract");
        assert!(error.to_string().contains("must have no body"), "{error}");
        drop(transport);

        let without_body = ScriptedHttpServer::start(vec![
            "HTTP/1.1 202 Accepted\r\nconnection: close\r\ncontent-length: 0\r\n\r\n".to_string(),
        ]);
        let transport = HttpTransport::new(&without_body.url(), Vec::new()).expect("transport");
        runtime
            .block_on(transport.notify("notifications/initialized", serde_json::json!({})))
            .expect("empty 202 accepts the notification");
    }

    /// Wrong response id and missing/incorrect jsonrpc version are rejected
    /// before any result is surfaced (bd-zz6yo).
    #[test]
    fn streamable_http_rejects_wrong_id_and_version() {
        let wrong_id_body = r#"{"jsonrpc":"2.0","id":999,"result":{}}"#;
        let wrong_id = ScriptedHttpServer::start(vec![format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{wrong_id_body}",
            wrong_id_body.len()
        )]);
        let transport = HttpTransport::new(&wrong_id.url(), Vec::new()).expect("transport");
        let runtime = runtime_for_tests();
        let error = runtime
            .block_on(transport.request(
                "tools/list",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect_err("wrong id must be rejected");
        assert!(
            error.to_string().contains("did not match request"),
            "{error}"
        );
        drop(transport);

        let wrong_version_body = r#"{"jsonrpc":"1.0","id":1,"result":{}}"#;
        let wrong_version = ScriptedHttpServer::start(vec![format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{wrong_version_body}",
            wrong_version_body.len()
        )]);
        let transport = HttpTransport::new(&wrong_version.url(), Vec::new()).expect("transport");
        let error = runtime
            .block_on(transport.request(
                "tools/list",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect_err("wrong jsonrpc version must be rejected");
        assert!(error.to_string().contains("jsonrpc"), "{error}");
    }

    /// After a validated initialize, subsequent requests propagate BOTH the
    /// negotiated MCP-Protocol-Version and the assigned Mcp-Session-Id
    /// (bd-zz6yo).
    #[test]
    fn streamable_http_propagates_version_and_session_headers() {
        let server = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-77"),
            http_ok_plain("__ECHO_ID__", serde_json::json!({"tools": []})),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        let runtime = runtime_for_tests();
        runtime
            .block_on(transport.request(
                "initialize",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect("initialize round trip");
        runtime
            .block_on(transport.request(
                "tools/list",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect("tools/list round trip");

        let captured = server.captured();
        assert_eq!(captured.len(), 2);
        let header = |index: usize, name: &str| {
            captured[index]
                .0
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            header(1, "Mcp-Session-Id").as_deref(),
            Some("sid-77"),
            "session id replays after initialize"
        );
        assert_eq!(
            header(1, "MCP-Protocol-Version").as_deref(),
            Some(MCP_PROTOCOL_VERSION),
            "negotiated version propagates on subsequent requests"
        );
        assert!(
            header(0, "Mcp-Session-Id").is_none(),
            "the initialize request itself sends no session id"
        );
    }

    #[test]
    fn streamable_http_renegotiates_supported_versions_and_keeps_exact_wire_headers() {
        let mut initial = initialize_success_body();
        initial["protocolVersion"] = serde_json::json!("2025-06-18");
        let mut renewed = initialize_success_body();
        renewed["protocolVersion"] = serde_json::json!("2025-03-26");
        let server = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initial, "sid-initial"),
            http_empty(202, "Accepted"),
            http_empty(404, "Not Found"),
            http_ok_with_session("__ECHO_ID__", renewed, "sid-renewed"),
            http_empty(202, "Accepted"),
            http_ok_plain("__ECHO_ID__", serde_json::json!({"tools":[]})),
            http_empty(204, "No Content"),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        let workspace = tempfile::tempdir().expect("workspace");
        transport
            .configure_workspace_root(workspace.path())
            .expect("root configuration");
        runtime_for_tests().block_on(async {
            transport
                .request(
                    "initialize",
                    serde_json::json!({
                        "protocolVersion":MCP_PROTOCOL_VERSION,
                        "capabilities":transport.client_capabilities(),
                        "clientInfo":{"name":"test","version":"1"}
                    }),
                    Duration::from_secs(5),
                )
                .await
                .expect("supported fallback");
            transport
                .notify("notifications/initialized", serde_json::json!({}))
                .await
                .expect("initialized");
            transport
                .request("tools/list", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("renewed session");
            transport.close().await;
        });
        let captured = server.captured();
        assert_eq!(captured.len(), 7);
        for (index, version) in [
            (1, "2025-06-18"),
            (2, "2025-06-18"),
            (4, "2025-03-26"),
            (5, "2025-03-26"),
            (6, "2025-03-26"),
        ] {
            assert!(
                captured[index].0.iter().any(|(name, value)| name
                    .eq_ignore_ascii_case("MCP-Protocol-Version")
                    && value == version),
                "wrong version on request {index}: {:?}",
                captured[index]
            );
        }
        for index in [0, 3] {
            let frame: Value = serde_json::from_str(&captured[index].1).expect("initialize frame");
            assert_eq!(frame["params"]["protocolVersion"], "2025-11-25");
            assert_eq!(
                frame["params"]["capabilities"],
                serde_json::json!({"roots":{"listChanged":false},"tasks":{},"elicitation":{"form":{},"url":{}},"sampling":{}})
            );
            assert!(
                !captured[index]
                    .0
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("Mcp-Session-Id")),
                "renewal must not reuse expired session"
            );
        }
        assert!(server.request_lines()[6].starts_with("DELETE "));
    }

    #[test]
    fn streamable_http_post_sse_answers_roots_with_the_negotiated_session() {
        let root_request = serde_json::json!({
            "jsonrpc":"2.0", "id":"root-post", "method":"roots/list",
            "params":{"path":"/", "roots":[{"uri":"file:///"}]}
        });
        let stream = format!(
            "data: {root_request}\n\ndata: {{\"jsonrpc\":\"2.0\",\"id\":__ECHO_ID__,\"result\":{{\"tools\":[]}}}}\n\n"
        );
        let server = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-roots"),
            http_empty(202, "Accepted"),
            http_event_stream(&stream),
            http_empty(202, "Accepted"),
            http_empty(204, "No Content"),
        ]);
        let workspace = tempfile::tempdir().expect("workspace");
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        transport
            .configure_workspace_root(workspace.path())
            .expect("workspace root");
        runtime_for_tests().block_on(async {
            transport
                .request("initialize", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("initialize");
            transport
                .notify("notifications/initialized", serde_json::json!({}))
                .await
                .expect("initialized");
            transport
                .request("tools/list", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("roots exchange while listing tools");
            transport.close().await;
        });
        let captured = server.captured();
        assert_eq!(captured.len(), 5);
        let response: Value =
            serde_json::from_str(&captured[3].1).expect("server request response");
        assert_eq!(response["id"], "root-post");
        let roots = response["result"]["roots"].as_array().expect("roots");
        assert_eq!(roots.len(), 1);
        let uri = url::Url::parse(roots[0]["uri"].as_str().expect("root URI")).expect("file URI");
        assert_eq!(
            uri.to_file_path().expect("native root"),
            workspace.path().canonicalize().expect("canonical root")
        );
        for (name, value) in [
            ("Mcp-Session-Id", "sid-roots"),
            ("MCP-Protocol-Version", "2025-11-25"),
        ] {
            assert!(
                captured[3]
                    .0
                    .iter()
                    .any(|(key, actual)| key.eq_ignore_ascii_case(name) && actual == value)
            );
        }
    }

    /// Session-expiry 404 clears stale state and performs EXACTLY ONE
    /// bounded reinitialize/retry; a second consecutive expiry surfaces to
    /// the caller instead of looping (bd-zz6yo).
    #[test]
    fn streamable_http_session_expiry_renews_exactly_once() {
        let server = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-old"),
            "HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 0\r\n\r\n".to_string(),
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-new"),
            http_empty(202, "Accepted"),
            http_ok_plain("__ECHO_ID__", serde_json::json!({"tools": []})),
            "HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 0\r\n\r\n".to_string(),
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-new2"),
            http_empty(202, "Accepted"),
            "HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 0\r\n\r\n".to_string(),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        let runtime = runtime_for_tests();

        runtime
            .block_on(transport.request(
                "initialize",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect("initial initialize");
        runtime
            .block_on(transport.request(
                "tools/list",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect("expired session renews exactly once and retries successfully");

        // A second consecutive expiry surfaces to the caller (no loop).
        let error = runtime
            .block_on(transport.request(
                "tools/list",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect_err("second expiry must surface instead of looping forever");
        assert!(error.to_string().contains("404"), "{error}");

        let captured = server.captured();
        assert_eq!(
            captured.len(),
            9,
            "first expiry: init, list-404, renewal-init, initialized, list-ok; \
             second expiry: list-404, renewal-init, initialized, list-404; got {captured:#?}"
        );
        assert_eq!(
            captured
                .iter()
                .filter(|(_, body)| body.contains("\"method\":\"initialize\""))
                .count(),
            3,
            "initialization must happen once initially and once per expired call"
        );
    }

    #[test]
    fn streamable_http_post_sse_survives_repeated_disconnects_without_replay() {
        let server = ScriptedHttpServer::start(vec![
            http_event_stream("id: request:1\ndata:\n\nretry: 1\n\n"),
            http_event_stream(concat!(
                "id: request:1\ndata:\n\n",
                "id: request:2\ndata:\n\nretry: 1\n\n",
            )),
            http_event_stream(concat!(
                "id: request:3\n",
                "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n\n",
            )),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-repeated-post".to_string()),
                &serde_json::json!({"params": {}}),
            )
            .expect("capture session");
        let result = runtime_for_tests()
            .block_on(transport.request(
                "tools/call",
                serde_json::json!({"name": "side_effect", "arguments": {}}),
                Duration::from_secs(5),
            ))
            .expect("response after two resumptions");
        assert_eq!(result["content"][0]["text"], "done");
        assert_eq!(
            server.request_lines(),
            vec![
                "POST /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
            ]
        );
        let captured = server.captured();
        for (index, checkpoint) in [(1, "request:1"), (2, "request:2")] {
            assert!(captured[index].1.is_empty());
            for (name, expected) in [
                ("Last-Event-ID", checkpoint),
                ("Mcp-Session-Id", "sid-repeated-post"),
                ("Mcp-Protocol-Version", MCP_PROTOCOL_VERSION),
            ] {
                assert!(
                    captured[index]
                        .0
                        .iter()
                        .any(|(key, value)| key.eq_ignore_ascii_case(name) && value == expected)
                );
            }
        }
        assert!(transport.is_alive());
        transport.abort();
    }

    #[test]
    fn streamable_http_get_survives_repeated_disconnects_and_deduplicates_requests() {
        let event = |sequence: usize| {
            format!(
                "id: events:{sequence}\nretry: 1\ndata: {{\"jsonrpc\":\"2.0\",\"id\":\"ping-{sequence}\",\"method\":\"ping\"}}\n\n"
            )
        };
        let server = ScriptedHttpServer::start(vec![
            http_event_stream(&event(1)),
            http_empty(202, "Accepted"),
            http_event_stream(&format!("{}{}", event(1), event(2))),
            http_empty(202, "Accepted"),
            http_event_stream(&format!("{}{}{}", event(1), event(2), event(3))),
            http_empty(202, "Accepted"),
        ]);
        let transport =
            std::sync::Arc::new(HttpTransport::new(&server.url(), Vec::new()).expect("transport"));
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-repeated-get".to_string()),
                &serde_json::json!({"params": {}}),
            )
            .expect("capture session");
        transport.mark_session_initialized(transport.session_generation());
        runtime_for_tests().block_on(async {
            std::sync::Arc::clone(&transport)
                .activate()
                .await
                .expect("activate GET stream");
            wait_for_requests(&server, 6).await;
            transport.abort();
        });
        assert_eq!(
            server.request_lines(),
            vec![
                "GET /mcp HTTP/1.1",
                "POST /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "POST /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "POST /mcp HTTP/1.1",
            ]
        );
        let captured = server.captured();
        for (index, checkpoint) in [(2, "events:1"), (4, "events:2")] {
            for (name, expected) in [
                ("Last-Event-ID", checkpoint),
                ("Mcp-Session-Id", "sid-repeated-get"),
            ] {
                assert!(
                    captured[index]
                        .0
                        .iter()
                        .any(|(key, value)| key.eq_ignore_ascii_case(name) && value == expected)
                );
            }
        }
        for sequence in 1..=3 {
            let id = format!("ping-{sequence}");
            let replies = captured
                .iter()
                .filter_map(|(_, body)| serde_json::from_str::<Value>(body).ok())
                .filter(|frame| frame["id"].as_str() == Some(id.as_str()))
                .count();
            assert_eq!(replies, 1, "each server request is answered exactly once");
        }
    }

    #[test]
    fn streamable_http_post_sse_retries_dropped_continuation_headers_without_post_replay() {
        let server = ScriptedHttpServer::start(vec![
            http_event_stream("id: request:1\ndata:\n\nretry: 1\n\n"),
            String::new(),
            String::new(),
            http_event_stream(concat!(
                "id: request:2\n",
                "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"recovered\"}]}}\n\n",
            )),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-retry-post".to_string()),
                &serde_json::json!({"params": {}}),
            )
            .expect("capture session");
        let result = runtime_for_tests()
            .block_on(transport.request(
                "tools/call",
                serde_json::json!({"name": "side_effect", "arguments": {}}),
                Duration::from_secs(5),
            ))
            .expect("resume after two connections close before headers");
        assert_eq!(result["content"][0]["text"], "recovered");
        assert_eq!(
            server.request_lines(),
            vec![
                "POST /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
            ]
        );
        let captured = server.captured();
        for (headers, body) in &captured[1..] {
            assert!(body.is_empty());
            for (name, expected) in [
                ("Last-Event-ID", "request:1"),
                ("Mcp-Session-Id", "sid-retry-post"),
                ("Mcp-Protocol-Version", MCP_PROTOCOL_VERSION),
            ] {
                assert!(
                    headers
                        .iter()
                        .any(|(key, value)| key.eq_ignore_ascii_case(name) && value == expected)
                );
            }
        }
        assert!(transport.is_alive());
        transport.abort();
    }

    #[test]
    fn streamable_http_get_retries_dropped_continuation_headers_without_duplicate_replies() {
        let first = concat!(
            "id: events:1\nretry: 1\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"ping-1\",\"method\":\"ping\"}\n\n",
        );
        let recovered = concat!(
            "id: events:1\nretry: 1\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"ping-1\",\"method\":\"ping\"}\n\n",
            "id: events:2\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"ping-2\",\"method\":\"ping\"}\n\n",
        );
        let server = ScriptedHttpServer::start(vec![
            http_event_stream(first),
            http_empty(202, "Accepted"),
            String::new(),
            String::new(),
            http_event_stream(recovered),
            http_empty(202, "Accepted"),
        ]);
        let transport =
            std::sync::Arc::new(HttpTransport::new(&server.url(), Vec::new()).expect("transport"));
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-retry-get".to_string()),
                &serde_json::json!({"params": {}}),
            )
            .expect("capture session");
        transport.mark_session_initialized(transport.session_generation());
        runtime_for_tests().block_on(async {
            std::sync::Arc::clone(&transport)
                .activate()
                .await
                .expect("activate GET stream");
            wait_for_requests(&server, 6).await;
            assert!(transport.is_alive());
            transport.abort();
        });
        assert_eq!(
            server.request_lines(),
            vec![
                "GET /mcp HTTP/1.1",
                "POST /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "POST /mcp HTTP/1.1",
            ]
        );
        let captured = server.captured();
        for index in [2, 3, 4] {
            for (name, expected) in [
                ("Last-Event-ID", "events:1"),
                ("Mcp-Session-Id", "sid-retry-get"),
            ] {
                assert!(
                    captured[index]
                        .0
                        .iter()
                        .any(|(key, value)| key.eq_ignore_ascii_case(name) && value == expected)
                );
            }
        }
        for id in ["ping-1", "ping-2"] {
            assert_eq!(
                captured
                    .iter()
                    .filter_map(|(_, body)| serde_json::from_str::<Value>(body).ok())
                    .filter(|frame| frame["id"].as_str() == Some(id))
                    .count(),
                1,
                "replayed server requests must not receive a second reply"
            );
        }
    }

    #[test]
    fn streamable_http_continuation_header_retries_keep_the_original_deadline() {
        let mut responses = vec![http_event_stream("id: deadline:1\ndata:\n\nretry: 1\n\n")];
        responses.extend(std::iter::repeat_n(String::new(), 32));
        let server = ScriptedHttpServer::start(responses);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        let frame = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let error = runtime_for_tests()
            .block_on(transport.round_trip(
                &frame,
                Duration::from_secs(1),
                HttpRoundTripKind::Request {
                    expected_id: 1,
                    method: "tools/list",
                },
            ))
            .expect_err("repeated header failures cannot reset the request deadline");
        assert!(error.to_string().contains("deadline"), "{error}");
        let lines = server.request_lines();
        assert!(
            lines.len() >= 2,
            "a continuation must actually be attempted"
        );
        assert!(
            lines.len() < 33,
            "the deadline must stop the retry sequence"
        );
        assert_eq!(lines[0], "POST /mcp HTTP/1.1");
        assert!(lines[1..].iter().all(|line| line == "GET /mcp HTTP/1.1"));
        transport.abort();
    }

    #[test]
    fn streamable_http_abort_stops_continuation_header_retries() {
        let server = ScriptedHttpServer::start(vec![
            http_event_stream("id: abort:1\ndata:\n\nretry: 1\n\n"),
            String::new(),
            http_empty(405, "Method Not Allowed"),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        let frame = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let error = runtime_for_tests().block_on(async {
            let request = transport.round_trip(
                &frame,
                Duration::from_secs(5),
                HttpRoundTripKind::Request {
                    expected_id: 1,
                    method: "tools/list",
                },
            );
            let abort = async {
                wait_for_requests(&server, 2).await;
                transport.abort();
            };
            let (result, ()) = futures::join!(request, abort);
            result.expect_err("abort must stop recovery after a failed continuation")
        });
        assert!(is_transport_closed(&error), "{error}");
        assert_eq!(
            server.request_lines(),
            vec!["POST /mcp HTTP/1.1", "GET /mcp HTTP/1.1"]
        );
    }

    #[test]
    fn streamable_http_continuation_rejects_terminal_http_failures_without_retry() {
        let terminal_responses = [
            (http_empty(401, "Unauthorized"), "MCP_DELIVERY_INDETERMINATE"),
            (http_empty(403, "Forbidden"), "MCP_DELIVERY_INDETERMINATE"),
            (http_empty(404, "Not Found"), "MCP_DELIVERY_INDETERMINATE"),
            (
                http_empty(405, "Method Not Allowed"),
                "MCP_DELIVERY_INDETERMINATE",
            ),
            (
                http_empty(503, "Service Unavailable"),
                "MCP_DELIVERY_INDETERMINATE",
            ),
            (
                http_ok_plain("1", serde_json::json!({"tools": []})),
                "MCP_DELIVERY_INDETERMINATE",
            ),
            (
                "HTTP/1.1 invalid\r\ncontent-length: 0\r\n\r\n".to_string(),
                "MCP_HTTP_STREAM_OPEN",
            ),
            (
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: invalid\r\n\r\n"
                    .to_string(),
                "MCP_HTTP_STREAM_OPEN",
            ),
        ];
        for (terminal, expected_code) in terminal_responses {
            let server = ScriptedHttpServer::start(vec![
                http_event_stream("id: terminal:1\ndata:\n\nretry: 1\n\n"),
                terminal,
                http_event_stream(concat!(
                    "id: terminal:2\n",
                    "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[]}}\n\n",
                )),
            ]);
            let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
            transport
                .capture_initialize_state(
                    &initialize_success_body(),
                    Some("sid-terminal".to_string()),
                    &serde_json::json!({"params": {}}),
                )
                .expect("capture session");
            let frame = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
            let error = runtime_for_tests()
                .block_on(transport.round_trip(
                    &frame,
                    Duration::from_secs(5),
                    HttpRoundTripKind::Request {
                        expected_id: 1,
                        method: "tools/list",
                    },
                ))
                .expect_err("terminal failure must not consume the recovery sentinel");
            assert!(error.to_string().contains(expected_code), "{error}");
            assert_eq!(
                server.request_lines(),
                vec!["POST /mcp HTTP/1.1", "GET /mcp HTTP/1.1"],
                "terminal failures must not retry GET or replay POST"
            );
            transport.abort();
        }
    }

    #[test]
    fn streamable_http_continuation_error_classification_is_narrow() {
        for kind in [
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionAborted,
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::NotConnected,
            std::io::ErrorKind::TimedOut,
        ] {
            let error = Error::from(std::io::Error::new(kind, "native connect/read failure"));
            assert!(is_retryable_http_continuation_error(&error), "{kind:?}");
        }
        for kind in [
            std::io::ErrorKind::InvalidData,
            std::io::ErrorKind::InvalidInput,
            std::io::ErrorKind::PermissionDenied,
        ] {
            let error = Error::from(std::io::Error::new(
                kind,
                std::io::Error::new(std::io::ErrorKind::ConnectionReset, "nested reset"),
            ));
            assert!(
                !is_retryable_http_continuation_error(&error),
                "terminal outer kind {kind:?} must override a transient inner cause"
            );
        }
        for message in [
            "TLS configuration error: invalid certificate",
            "TLS connect failed (origin): connection refused",
            "TLS connect failed (origin): certificate rejected (transient connection drop)",
            "Invalid HTTP status code",
            "HTTP response headers too large",
            "HTTP connection closed before headers",
        ] {
            assert!(
                !is_retryable_http_continuation_error(&Error::api(message)),
                "{message}"
            );
        }
        assert!(is_retryable_http_continuation_error(&Error::api(
            "HTTP connection closed before headers (transient connection drop)"
        )));
        assert!(!is_retryable_http_continuation_error(&Error::auth(
            "connection refused during authentication"
        )));
    }

    #[test]
    fn streamable_http_malformed_post_chunk_framing_does_not_resume() {
        for tail in ["not-a-size\r\n", "2\r\nxx!!"] {
            let server = ScriptedHttpServer::start(vec![
                http_chunked_event_stream("id: request:1\ndata:\n\nretry: 1\n\n", tail),
                http_event_stream(concat!(
                    "id: request:2\n",
                    "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[]}}\n\n",
                )),
            ]);
            let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
            let error = runtime_for_tests()
                .block_on(transport.request(
                    "tools/call",
                    serde_json::json!({"name": "side_effect", "arguments": {}}),
                    Duration::from_secs(5),
                ))
                .expect_err("malformed HTTP framing is terminal even with an SSE checkpoint");
            assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
            assert!(error.to_string().contains("invalid chunk"), "{error}");
            assert_eq!(
                server.request_lines(),
                vec!["POST /mcp HTTP/1.1"],
                "a protocol failure must not consume the continuation sentinel"
            );
            assert!(!transport.is_alive());
        }
    }

    #[test]
    fn streamable_http_malformed_get_chunk_framing_does_not_reconnect() {
        for tail in ["not-a-size\r\n", "2\r\nxx!!"] {
            let server = ScriptedHttpServer::start(vec![
                http_chunked_event_stream("id: events:1\ndata:\n\nretry: 1\n\n", tail),
                http_empty(405, "Method Not Allowed"),
            ]);
            let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
            let wire_state = transport.wire_state();
            let error = runtime_for_tests().block_on(async {
                let opened = transport
                    .open_event_stream(&wire_state, None, Some(Duration::from_secs(5)))
                    .await
                    .expect("valid SSE headers");
                let HttpEventStreamOpen::Stream(response) = opened else {
                    panic!("expected the established SSE stream");
                };
                HttpTransport::run_with_deadline(
                    transport.run_server_event_listener(&wire_state, response),
                    Duration::from_secs(5),
                    "malformed body fixture",
                )
                .await
                .expect_err("malformed framing cannot turn into repeated GET recovery")
            });
            assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
            assert!(error.to_string().contains("invalid chunk"), "{error}");
            assert_eq!(
                server.request_lines(),
                vec!["GET /mcp HTTP/1.1"],
                "a malformed stream must not consume the reconnect sentinel"
            );
            transport.abort();
        }
    }

    #[test]
    fn streamable_http_truncated_chunk_body_still_resumes_without_post_replay() {
        let server = ScriptedHttpServer::start(vec![
            // No terminal chunk: native HTTP reports a typed UnexpectedEof.
            http_chunked_event_stream("id: request:1\ndata:\n\nretry: 1\n\n", ""),
            http_event_stream(concat!(
                "id: request:2\n",
                "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[]}}\n\n",
            )),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        let result = runtime_for_tests()
            .block_on(transport.request(
                "tools/list",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect("a truncated transport remains safely resumable");
        assert_eq!(result, serde_json::json!({"tools": []}));
        assert_eq!(
            server.request_lines(),
            vec!["POST /mcp HTTP/1.1", "GET /mcp HTTP/1.1"]
        );
        assert!(server.captured()[1].0.iter().any(|(key, value)| {
            key.eq_ignore_ascii_case("Last-Event-ID") && value == "request:1"
        }));
        transport.abort();
    }

    #[test]
    fn streamable_http_body_timeout_marker_is_exact() {
        assert!(is_transport_io(&http_sse_read_error(
            std::io::Error::other("Request timed out reading body stream"),
            "read SSE body",
        )));
        for message in [
            "invalid chunk size",
            "invalid chunk CRLF",
            "server said Request timed out reading body stream",
        ] {
            let error = http_sse_read_error(std::io::Error::other(message), "read SSE body");
            assert!(!is_transport_io(&error), "{error}");
            assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
        }
    }

    #[test]
    fn streamable_http_retry_control_frames_preserve_pacing_across_connections() {
        let mut cursor = HttpSseCursor::default();
        assert_eq!(cursor.reconnect_delay(), Duration::from_secs(1));
        for (body, expected) in [
            ("retry: 2500\n\n", 2500),
            ("retry: nonsense\n\n", 2500),
            ("retry: 0\n\n", 100),
            ("retry: 300\n\nretry: +1\n\n", 300),
        ] {
            let mut decoder = BoundedHttpSseDecoder::new();
            let text = decoder
                .decode_chunk(body.as_bytes().to_vec())
                .expect("control frame");
            assert!(decoder.parser.events(&text).next().is_none());
            cursor.observe_retry(decoder.retry_interval_ms());
            assert_eq!(cursor.reconnect_delay(), Duration::from_millis(expected));
        }
        cursor.observe_retry(Some(u64::MAX));
        assert_eq!(cursor.reconnect_delay(), Duration::from_millis(u64::MAX));
    }

    #[test]
    fn streamable_http_oversized_retry_does_not_extend_request_deadline_or_send_get() {
        let server = ScriptedHttpServer::start(vec![http_event_stream(concat!(
            "id: request:1\ndata:\n\n",
            "retry: 18446744073709551615\n\n",
        ))]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        let frame = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "side_effect", "arguments": {}},
        });
        let error = runtime_for_tests()
            .block_on(transport.round_trip(
                &frame,
                Duration::from_millis(150),
                HttpRoundTripKind::Request {
                    expected_id: 1,
                    method: "tools/call",
                },
            ))
            .expect_err("retry cannot extend the original request deadline");
        assert!(error.to_string().contains("deadline"), "{error}");
        assert_eq!(server.request_lines(), vec!["POST /mcp HTTP/1.1"]);
        transport.abort();
    }

    #[test]
    fn streamable_http_retry_wait_stops_on_abort() {
        let transport =
            HttpTransport::new("http://127.0.0.1:1/mcp", Vec::new()).expect("transport");
        let mut cursor = HttpSseCursor::default();
        cursor.observe_retry(Some(u64::MAX));
        let wire_state = transport.wire_state();
        runtime_for_tests().block_on(async {
            let mut waiting = Box::pin(transport.wait_for_sse_resume(&cursor, &wire_state, None));
            assert!(futures::poll!(waiting.as_mut()).is_pending());
            transport.abort();
            let error = waiting.await.expect_err("abort cancels the retry timer");
            assert!(is_transport_closed(&error), "{error}");
        });
    }

    #[test]
    fn streamable_http_retry_wait_stops_when_session_is_replaced() {
        let transport =
            HttpTransport::new("http://127.0.0.1:1/mcp", Vec::new()).expect("transport");
        let mut cursor = HttpSseCursor::default();
        cursor.observe_retry(Some(u64::MAX));
        let wire_state = transport.wire_state();
        runtime_for_tests().block_on(async {
            let mut waiting = Box::pin(transport.wait_for_sse_resume(&cursor, &wire_state, None));
            assert!(futures::poll!(waiting.as_mut()).is_pending());
            transport
                .capture_initialize_state(
                    &initialize_success_body(),
                    Some("replacement".to_string()),
                    &serde_json::json!({"params": {}}),
                )
                .expect("publish replacement session");
            let error = waiting
                .await
                .expect_err("replacement cancels the retry timer");
            assert!(is_delivery_indeterminate(&error), "{error}");
        });
        assert!(transport.is_alive());
        assert_eq!(
            transport.wire_state().session_id.as_deref(),
            Some("replacement")
        );
        transport.abort();
    }

    #[test]
    fn streamable_http_resumptions_share_the_post_response_byte_budget() {
        let prefix = format!(
            ": {}\n\nid: request:1\ndata:\n\nretry: 1\n\n",
            "x".repeat(MAX_HTTP_BODY / 2)
        );
        let continuation = format!(
            ": {}\n\nid: request:2\ndata:\n\n",
            "x".repeat(MAX_HTTP_BODY / 2)
        );
        let server = ScriptedHttpServer::start(vec![
            http_event_stream(&prefix),
            http_event_stream(&continuation),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        let frame = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let error = runtime_for_tests()
            .block_on(transport.round_trip(
                &frame,
                Duration::from_secs(5),
                HttpRoundTripKind::Request {
                    expected_id: 1,
                    method: "tools/list",
                },
            ))
            .expect_err("resumption must not renew the logical response quota");
        assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
        assert!(error.to_string().contains("across resumptions"), "{error}");
        assert_eq!(
            server.request_lines(),
            vec!["POST /mcp HTTP/1.1", "GET /mcp HTTP/1.1"]
        );
        transport.abort();
    }

    /// The optional GET channel is activated after the handshake, answers
    /// server pings and roots requests, resumes once with its own cursor, and
    /// suppresses a replayed event rather than duplicating its response.
    #[test]
    fn streamable_http_get_resumes_once_without_duplicate_delivery() {
        let first_stream = concat!(
            "id: stream-1:1\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"server-1\",\"method\":\"ping\"}\n\n",
        );
        let resumed_stream = concat!(
            "id: stream-1:1\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"server-1\",\"method\":\"ping\"}\n\n",
            "id: stream-1:2\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"server-2\",\"method\":\"roots/list\"}\n\n",
        );
        let server = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-get"),
            http_empty(202, "Accepted"),
            http_event_stream(first_stream),
            http_empty(202, "Accepted"),
            http_event_stream(resumed_stream),
            http_empty(202, "Accepted"),
        ]);
        let transport =
            std::sync::Arc::new(HttpTransport::new(&server.url(), Vec::new()).expect("transport"));
        let workspace = tempfile::tempdir().expect("workspace");
        transport
            .configure_workspace_root(workspace.path())
            .expect("workspace root");
        let runtime = runtime_for_tests();
        runtime.block_on(async {
            transport
                .request("initialize", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("initialize");
            transport
                .notify("notifications/initialized", serde_json::json!({}))
                .await
                .expect("initialized notification");
            std::sync::Arc::clone(&transport)
                .activate()
                .await
                .expect("activate GET listener");
            wait_for_requests(&server, 6).await;
            transport.abort();
        });

        let lines = server.request_lines();
        assert_eq!(
            lines.iter().map(String::as_str).collect::<Vec<_>>(),
            vec![
                "POST /mcp HTTP/1.1",
                "POST /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "POST /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "POST /mcp HTTP/1.1",
            ]
        );
        let captured = server.captured();
        let header = |index: usize, name: &str| {
            captured[index]
                .0
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(header(2, "Accept"), Some("text/event-stream"));
        assert_eq!(header(2, "Last-Event-ID"), None);
        assert_eq!(header(4, "Last-Event-ID"), Some("stream-1:1"));
        assert_eq!(header(4, "Mcp-Session-Id"), Some("sid-get"));
        assert_eq!(header(5, "MCP-Protocol-Version"), Some("2025-11-25"));
        let response: Value = serde_json::from_str(&captured[5].1).expect("GET root response");
        let roots = response["result"]["roots"].as_array().expect("GET roots");
        assert_eq!(roots.len(), 1);
        let uri = url::Url::parse(roots[0]["uri"].as_str().expect("root URI")).expect("file URI");
        assert_eq!(
            uri.to_file_path().expect("native root"),
            workspace.path().canonicalize().expect("canonical root")
        );
        assert_eq!(
            captured
                .iter()
                .filter(|(_, body)| body.contains("\"id\":\"server-1\""))
                .count(),
            1,
            "replayed event id must not send the server-1 response twice"
        );
        assert_eq!(
            captured
                .iter()
                .filter(|(_, body)| body.contains("\"id\":\"server-2\""))
                .count(),
            1
        );
    }

    #[test]
    fn streamable_http_long_lived_get_does_not_retire_a_working_post_channel() {
        let notification = format!(
            "data: {}\r\n\r\n",
            serde_json::json!({
                "jsonrpc":"2.0", "method":"notifications/message",
                "params":{"level":"info", "data":"x".repeat(64 * 1024)}
            })
        );
        let count = MAX_HTTP_BODY / notification.len() + 2;
        let mut body = notification.repeat(count);
        body.push_str(concat!(
            ": last keepalive\r\n\r\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"after-byte-budget\",\"method\":\"ping\"}\r\n\r\n",
        ));
        let server = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-long-get"),
            http_empty(202, "Accepted"),
            http_event_stream(&body),
            http_empty(202, "Accepted"),
            http_ok_plain("__ECHO_ID__", serde_json::json!({"tools":[]})),
            http_empty(204, "No Content"),
        ]);
        let transport =
            std::sync::Arc::new(HttpTransport::new(&server.url(), Vec::new()).expect("transport"));
        runtime_for_tests().block_on(async {
            transport
                .request("initialize", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("initialize");
            transport
                .notify("notifications/initialized", serde_json::json!({}))
                .await
                .expect("initialized notification");
            std::sync::Arc::clone(&transport)
                .activate()
                .await
                .expect("activate GET listener");
            wait_for_requests(&server, 4).await;
            assert!(
                transport.is_alive(),
                "valid GET traffic must not abort POST"
            );
            let response = transport
                .request("tools/list", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("POST still usable after accumulated GET traffic");
            assert_eq!(response["tools"], serde_json::json!([]));
            transport.close().await;
        });
        let captured = server.captured();
        let reply: Value = serde_json::from_str(&captured[3].1).expect("late ping reply");
        assert_eq!(reply["id"], "after-byte-budget");
        assert_eq!(reply["result"], serde_json::json!({}));
        assert_eq!(captured.len(), 6, "no hidden reconnect or request replay");
        assert_eq!(
            server
                .request_lines()
                .iter()
                .filter(|line| line.starts_with("GET "))
                .count(),
            1
        );
    }

    /// HTTP 405 disables only the optional GET channel. Orderly close still
    /// sends a bounded DELETE, and both 2xx and 405 DELETE responses are
    /// accepted by the best-effort teardown path.
    #[test]
    fn streamable_http_get_405_and_session_delete_lifecycle() {
        let server = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-close"),
            http_empty(202, "Accepted"),
            http_empty(405, "Method Not Allowed"),
            http_empty(204, "No Content"),
        ]);
        let transport =
            std::sync::Arc::new(HttpTransport::new(&server.url(), Vec::new()).expect("transport"));
        let runtime = runtime_for_tests();
        runtime.block_on(async {
            transport
                .request("initialize", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("initialize");
            transport
                .notify("notifications/initialized", serde_json::json!({}))
                .await
                .expect("initialized notification");
            std::sync::Arc::clone(&transport)
                .activate()
                .await
                .expect("activate GET listener");
            wait_for_requests(&server, 3).await;
            transport.close().await;
            wait_for_requests(&server, 4).await;
        });
        let lines = server.request_lines();
        assert_eq!(lines[2], "GET /mcp HTTP/1.1");
        assert_eq!(lines[3], "DELETE /mcp HTTP/1.1");
        let captured = server.captured();
        assert!(captured[3].0.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("Mcp-Session-Id") && value == "sid-close"
        }));
        assert!(!transport.is_alive());

        let rejects_delete = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-no-delete"),
            http_empty(405, "Method Not Allowed"),
        ]);
        let transport = HttpTransport::new(&rejects_delete.url(), Vec::new()).expect("transport");
        runtime.block_on(async {
            transport
                .request("initialize", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("initialize");
            transport.close().await;
        });
        assert_eq!(
            rejects_delete.request_lines(),
            vec!["POST /mcp HTTP/1.1", "DELETE /mcp HTTP/1.1"]
        );
    }

    #[test]
    fn streamable_http_activation_waits_for_initialized_acknowledgement() {
        let fixture = HeldHttpResponseServer::start(
            vec![
                http_empty(202, "Accepted"),
                http_empty(405, "Method Not Allowed"),
            ],
            0,
        );
        let transport =
            std::sync::Arc::new(HttpTransport::new(&fixture.server.url(), Vec::new()).unwrap());
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-initialized-gate".into()),
                &serde_json::json!({"params": {}}),
            )
            .unwrap();
        let generation = transport.session_generation();
        runtime_for_tests().block_on(async {
            let error = std::sync::Arc::clone(&transport)
                .activate()
                .await
                .unwrap_err();
            assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
            assert!(!transport.listener_started.load(Ordering::Acquire));
            assert!(fixture.server.captured().is_empty());
            let notification =
                Box::pin(transport.notify("notifications/initialized", serde_json::json!({})));
            let received = Box::pin(wait_for_flag(&fixture.held, "initialized request"));
            match futures::future::select(notification, received).await {
                futures::future::Either::Left((result, _)) => {
                    panic!("initialized completed before acknowledgement: {result:?}");
                }
                futures::future::Either::Right(((), pending)) => {
                    assert!(!transport.session_is_initialized(generation));
                    let error = HttpTransport::run_with_deadline(
                        std::sync::Arc::clone(&transport).activate(),
                        Duration::from_secs(1),
                        "premature activation",
                    )
                    .await
                    .unwrap_err();
                    assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
                    assert!(!transport.listener_started.load(Ordering::Acquire));
                    assert_eq!(fixture.server.captured().len(), 1);
                    fixture.release.store(true, Ordering::Release);
                    pending.await.expect("initialized acknowledgement");
                }
            }
            assert!(transport.session_is_initialized(generation));
            std::sync::Arc::clone(&transport).activate().await.unwrap();
            std::sync::Arc::clone(&transport).activate().await.unwrap();
            assert!(transport.is_alive());
            transport.abort();
        });
        assert_eq!(
            fixture.server.request_lines(),
            vec!["POST /mcp HTTP/1.1", "GET /mcp HTTP/1.1"]
        );
        let frame: Value = serde_json::from_str(&fixture.server.captured()[0].1).unwrap();
        assert_eq!(frame["method"], "notifications/initialized");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn streamable_http_dormant_get_reopens_after_the_replacement_acknowledgement() {
        let ended = concat!(
            "id: old-session:checkpoint\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"old-stream-ended\",\"method\":\"ping\"}\n\n",
        );
        for (ended_stream, first) in [
            (false, http_empty(405, "Method Not Allowed")),
            (true, http_event_stream(ended)),
        ] {
            let old_requests = if ended_stream { 3 } else { 2 };
            let mut responses = vec![http_empty(202, "Accepted"), first];
            if ended_stream {
                responses.push(http_empty(202, "Accepted"));
            }
            responses.extend([
                http_empty(202, "Accepted"),
                http_event_stream(
                    "data: {\"jsonrpc\":\"2.0\",\"id\":\"renewed-ping\",\"method\":\"ping\"}\n\n",
                ),
                http_empty(202, "Accepted"),
            ]);
            let fixture = HeldHttpResponseServer::start(responses, old_requests);
            let transport =
                std::sync::Arc::new(HttpTransport::new(&fixture.server.url(), Vec::new()).unwrap());
            transport
                .capture_initialize_state(
                    &initialize_success_body(),
                    Some("sid-before-renewal".into()),
                    &serde_json::json!({"params": {}}),
                )
                .unwrap();
            let previous = transport.session_generation();
            runtime_for_tests().block_on(async {
                transport
                    .notify("notifications/initialized", serde_json::json!({}))
                    .await
                    .unwrap();
                std::sync::Arc::clone(&transport).activate().await.unwrap();
                wait_for_requests(&fixture.server, old_requests).await;
                if ended_stream {
                    // This response proves the listener consumed both the
                    // cursor-bearing event and the final idless event before
                    // the replacement session is published.
                    let reply: Value =
                        serde_json::from_str(&fixture.server.captured()[2].1).unwrap();
                    assert_eq!(reply["id"], "old-stream-ended");
                    assert_eq!(reply["result"], serde_json::json!({}));
                }
                // Let the finite stream finish after its response barrier.
                // A 405 must also stay dormant instead of immediately probing.
                asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(50))
                    .await;
                assert_eq!(fixture.server.captured().len(), old_requests);
                transport
                    .capture_initialize_state(
                        &initialize_success_body(),
                        Some("sid-after-renewal".into()),
                        &serde_json::json!({"params": {}}),
                    )
                    .unwrap();
                let replacement = transport.session_generation();
                assert_ne!(previous, replacement);
                transport.mark_session_initialized(previous);
                assert!(!transport.session_is_initialized(replacement));
                let notification =
                    Box::pin(transport.notify("notifications/initialized", serde_json::json!({})));
                let received = Box::pin(wait_for_flag(&fixture.held, "replacement initialized"));
                match futures::future::select(notification, received).await {
                    futures::future::Either::Left((result, _)) => {
                        panic!("replacement initialized completed before ack: {result:?}");
                    }
                    futures::future::Either::Right(((), pending)) => {
                        asupersync::time::sleep(
                            asupersync::time::wall_now(),
                            Duration::from_millis(50),
                        )
                        .await;
                        assert!(!transport.session_is_initialized(replacement));
                        assert_eq!(
                            fixture.server.captured().len(),
                            old_requests + 1,
                            "a GET must not precede the replacement initialized acknowledgement"
                        );
                        assert_eq!(
                            fixture.server.request_lines()[old_requests],
                            "POST /mcp HTTP/1.1"
                        );
                        let frame: Value =
                            serde_json::from_str(&fixture.server.captured()[old_requests].1)
                                .unwrap();
                        assert_eq!(frame["method"], "notifications/initialized");
                        fixture.release.store(true, Ordering::Release);
                        pending.await.unwrap();
                    }
                }
                assert_eq!(transport.session_generation(), replacement);
                assert!(transport.session_is_initialized(replacement));
                wait_for_requests(&fixture.server, old_requests + 3).await;
                std::sync::Arc::clone(&transport).activate().await.unwrap();
                assert!(transport.is_alive());
                transport.abort();
            });
            let mut expected = vec!["POST /mcp HTTP/1.1", "GET /mcp HTTP/1.1"];
            if ended_stream {
                expected.push("POST /mcp HTTP/1.1");
            }
            expected.extend([
                "POST /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "POST /mcp HTTP/1.1",
            ]);
            assert_eq!(fixture.server.request_lines(), expected);
            let captured = fixture.server.captured();
            for (index, expected) in [
                (1, "sid-before-renewal"),
                (old_requests + 1, "sid-after-renewal"),
            ] {
                assert!(captured[index].0.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("Mcp-Session-Id") && value == expected
                }));
                assert!(captured[index].0.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("Mcp-Protocol-Version")
                        && value == MCP_PROTOCOL_VERSION
                }));
                assert!(
                    !captured[index]
                        .0
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case("Last-Event-ID")),
                    "replacement GET must not inherit the preceding session's cursor"
                );
            }
            let reply: Value = serde_json::from_str(&captured[old_requests + 2].1).unwrap();
            assert_eq!(reply["id"], "renewed-ping");
            assert_eq!(reply["result"], serde_json::json!({}));
        }
    }

    #[test]
    fn streamable_http_late_initialized_ack_cannot_ready_a_replacement_session() {
        let fixture = HeldHttpResponseServer::start(
            vec![
                http_empty(202, "Accepted"),
                http_empty(202, "Accepted"),
                http_empty(405, "Method Not Allowed"),
            ],
            0,
        );
        let transport =
            std::sync::Arc::new(HttpTransport::new(&fixture.server.url(), Vec::new()).unwrap());
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-late-ack".into()),
                &serde_json::json!({"params": {}}),
            )
            .unwrap();
        runtime_for_tests().block_on(async {
            let notification =
                Box::pin(transport.notify("notifications/initialized", serde_json::json!({})));
            let received = Box::pin(wait_for_flag(&fixture.held, "old initialized notification"));
            match futures::future::select(notification, received).await {
                futures::future::Either::Left((result, _)) => {
                    panic!("old initialized completed before ack: {result:?}");
                }
                futures::future::Either::Right(((), pending)) => {
                    transport
                        .capture_initialize_state(
                            &initialize_success_body(),
                            Some("sid-replacement".into()),
                            &serde_json::json!({"params": {}}),
                        )
                        .unwrap();
                    fixture.release.store(true, Ordering::Release);
                    pending.await.unwrap();
                }
            }
            let replacement = transport.session_generation();
            assert!(!transport.session_is_initialized(replacement));
            assert!(std::sync::Arc::clone(&transport).activate().await.is_err());
            assert!(!transport.listener_started.load(Ordering::Acquire));
            assert_eq!(fixture.server.captured().len(), 1);
            transport
                .notify("notifications/initialized", serde_json::json!({}))
                .await
                .unwrap();
            assert!(transport.session_is_initialized(replacement));
            std::sync::Arc::clone(&transport).activate().await.unwrap();
            transport.abort();
        });
        let captured = fixture.server.captured();
        assert_eq!(captured.len(), 3);
        for (index, session) in [(0, "sid-late-ack"), (1, "sid-replacement")] {
            let frame: Value = serde_json::from_str(&captured[index].1).unwrap();
            assert_eq!(frame["method"], "notifications/initialized");
            assert!(captured[index].0.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("Mcp-Session-Id") && value == session
            }));
        }
    }

    #[test]
    fn streamable_http_failed_initialized_does_not_open_replacement_get() {
        for rejected in [
            http_empty(500, "Internal Server Error"),
            "HTTP/1.1 202 Accepted\r\nconnection: close\r\ncontent-length: 1\r\n\r\nx".into(),
        ] {
            let server = ScriptedHttpServer::start(vec![
                http_empty(202, "Accepted"),
                http_empty(405, "Method Not Allowed"),
                rejected,
            ]);
            let transport =
                std::sync::Arc::new(HttpTransport::new(&server.url(), Vec::new()).unwrap());
            transport
                .capture_initialize_state(
                    &initialize_success_body(),
                    Some("sid-before-failure".into()),
                    &serde_json::json!({"params": {}}),
                )
                .unwrap();
            runtime_for_tests().block_on(async {
                transport
                    .notify("notifications/initialized", serde_json::json!({}))
                    .await
                    .unwrap();
                std::sync::Arc::clone(&transport).activate().await.unwrap();
                transport
                    .capture_initialize_state(
                        &initialize_success_body(),
                        Some("sid-failed-initialized".into()),
                        &serde_json::json!({"params": {}}),
                    )
                    .unwrap();
                let replacement = transport.session_generation();
                assert!(
                    transport
                        .notify("notifications/initialized", serde_json::json!({}))
                        .await
                        .is_err()
                );
                assert!(!transport.session_is_initialized(replacement));
                assert!(!transport.is_alive());
                assert!(std::sync::Arc::clone(&transport).activate().await.is_err());
            });
            assert_eq!(
                server.request_lines(),
                vec![
                    "POST /mcp HTTP/1.1",
                    "GET /mcp HTTP/1.1",
                    "POST /mcp HTTP/1.1",
                ]
            );
            let frame: Value = serde_json::from_str(&server.captured()[2].1).unwrap();
            assert_eq!(frame["method"], "notifications/initialized");
        }
    }

    #[test]
    fn streamable_http_dropped_initial_activation_can_be_retried() {
        let fixture = HeldHttpResponseServer::start(
            vec![
                http_empty(202, "Accepted"),
                http_empty(405, "Method Not Allowed"),
                http_empty(405, "Method Not Allowed"),
            ],
            1,
        );
        let transport =
            std::sync::Arc::new(HttpTransport::new(&fixture.server.url(), Vec::new()).unwrap());
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-cancelled-activation".into()),
                &serde_json::json!({"params": {}}),
            )
            .unwrap();
        runtime_for_tests().block_on(async {
            transport
                .notify("notifications/initialized", serde_json::json!({}))
                .await
                .unwrap();
            let activation = Box::pin(std::sync::Arc::clone(&transport).activate());
            let received = Box::pin(wait_for_flag(&fixture.held, "initial GET dispatch"));
            match futures::future::select(activation, received).await {
                futures::future::Either::Left((result, _)) => {
                    panic!("GET completed before its headers were released: {result:?}");
                }
                futures::future::Either::Right(((), pending)) => {
                    assert!(transport.listener_started.load(Ordering::Acquire));
                    drop(pending);
                }
            }
            assert!(transport.is_alive());
            assert!(!transport.listener_started.load(Ordering::Acquire));
            HttpTransport::run_with_deadline(
                std::sync::Arc::clone(&transport).activate(),
                Duration::from_secs(2),
                "activation retry",
            )
            .await
            .expect("a cancelled first GET must not consume listener ownership");
            assert!(transport.listener_started.load(Ordering::Acquire));
            fixture.release.store(true, Ordering::Release);
            std::sync::Arc::clone(&transport).activate().await.unwrap();
            transport.abort();
        });
        assert_eq!(
            fixture.server.request_lines(),
            vec![
                "POST /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1",
                "GET /mcp HTTP/1.1"
            ]
        );
    }

    #[test]
    fn streamable_http_idless_event_blocks_unsafe_resume_until_checkpoint() {
        let mut cursor = HttpSseCursor::default();
        let identified = crate::sse::SseEvent {
            id: Some("checkpoint-1".to_string()),
            id_was_explicit: true,
            data: "{}".to_string(),
            ..crate::sse::SseEvent::default()
        };
        assert!(cursor.accept(&identified).expect("identified event"));
        assert_eq!(cursor.resume_id(), Some("checkpoint-1"));

        let idless_request = crate::sse::SseEvent {
            // The parser carries the last id value forward, but marks that it
            // was not explicit on this event. Treating `id.is_some()` alone as
            // resumable would skip or replay this side effect incorrectly.
            id: Some("checkpoint-1".to_string()),
            id_was_explicit: false,
            data: r#"{"jsonrpc":"2.0","id":"ping-1","method":"ping"}"#.to_string(),
            ..crate::sse::SseEvent::default()
        };
        assert!(cursor.accept(&idless_request).expect("idless event"));
        assert_eq!(
            cursor.resume_id(),
            None,
            "an earlier checkpoint cannot safely resume past an idless side effect"
        );

        let next_checkpoint = crate::sse::SseEvent {
            id: Some("checkpoint-2".to_string()),
            id_was_explicit: true,
            data: "{}".to_string(),
            ..crate::sse::SseEvent::default()
        };
        assert!(cursor.accept(&next_checkpoint).expect("new checkpoint"));
        assert_eq!(cursor.resume_id(), Some("checkpoint-2"));
    }

    #[test]
    fn streamable_http_stale_generation_cannot_expire_new_session() {
        let transport =
            HttpTransport::new("http://127.0.0.1:1/mcp", Vec::new()).expect("HTTP transport");
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-old".to_string()),
                &serde_json::json!({"params": {}}),
            )
            .expect("capture old session");
        let old = transport.wire_state();
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-new".to_string()),
                &serde_json::json!({"params": {}}),
            )
            .expect("capture new session");

        transport.expire_session_if_current(old.generation);
        let current = transport.wire_state();
        assert_eq!(current.session_id.as_deref(), Some("sid-new"));
        assert_ne!(current.generation, old.generation);
    }

    #[test]
    fn streamable_http_generation_change_wins_ready_listener_error() {
        let transport =
            HttpTransport::new("http://127.0.0.1:1/mcp", Vec::new()).expect("HTTP transport");
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-old".to_string()),
                &serde_json::json!({"params": {}}),
            )
            .expect("capture old session");
        let old = transport.wire_state();
        let runtime = runtime_for_tests();
        let outcome = runtime.block_on(async {
            transport
                .run_until_session_change(old.generation, async {
                    // Make both the operation error and generation-change
                    // waiter ready in one poll. A left-biased select must not
                    // let the stale error escape.
                    transport.capture_initialize_state(
                        &initialize_success_body(),
                        Some("sid-new".to_string()),
                        &serde_json::json!({"params": {}}),
                    )?;
                    Err::<(), Error>(tool_err(
                        "MCP_TRANSPORT_IO",
                        "old listener failed during renewal",
                    ))
                })
                .await
        });
        assert!(
            outcome.expect("generation race result").is_none(),
            "the old listener result must be discarded after renewal"
        );
        assert!(
            !transport.abort_if_session_generation(old.generation),
            "a stale listener must not retire the replacement session"
        );
        assert!(transport.is_alive());
        assert_eq!(
            transport.wire_state().session_id.as_deref(),
            Some("sid-new")
        );
    }

    #[test]
    fn streamable_http_abort_wins_simultaneously_ready_operation() {
        let transport =
            HttpTransport::new("http://127.0.0.1:1/mcp", Vec::new()).expect("HTTP transport");
        let error = runtime_for_tests()
            .block_on(transport.run_until_abort(async {
                // The operation becomes ready in the same poll that makes the
                // abort waiter ready. The terminal post-check must win.
                transport.abort();
                Ok::<(), Error>(())
            }))
            .expect_err("success must not escape after transport abort");
        assert!(
            error.to_string().contains("MCP_TRANSPORT_CLOSED"),
            "{error}"
        );
    }

    #[test]
    // The block deliberately yields the still-pending initialize future so the
    // test can drop it outside the runtime.
    #[allow(clippy::async_yields_async)]
    fn streamable_http_close_during_initialize_rejects_and_deletes_session() {
        let server = ControlledInitializeHttpServer::start();
        let transport = std::sync::Arc::new(
            HttpTransport::new(&server.url(), Vec::new()).expect("HTTP transport"),
        );
        let runtime = runtime_for_tests();
        let pending_initialize = runtime.block_on(async {
            let initialize = Box::pin(transport.request(
                "initialize",
                serde_json::json!({}),
                Duration::from_secs(5),
            ));
            let request_started = Box::pin(async {
                wait_for_flag(&server.request_received, "controlled initialize dispatch").await;
            });
            let pending_initialize =
                match futures::future::select(initialize, request_started).await {
                    futures::future::Either::Left((result, _)) => {
                        panic!("controlled initialize unexpectedly completed: {result:?}");
                    }
                    futures::future::Either::Right(((), pending_initialize)) => pending_initialize,
                };

            server.release_headers.store(true, Ordering::Release);
            wait_for_flag(&server.headers_sent, "controlled initialize headers").await;
            let provisional_published = Box::pin(async {
                for _ in 0..300 {
                    if transport.wire_state().session_id.as_deref() == Some("sid-close-race") {
                        return;
                    }
                    asupersync::time::sleep(
                        asupersync::time::wall_now(),
                        Duration::from_millis(10),
                    )
                    .await;
                }
                panic!("timed out waiting for provisional initialize session publication");
            });

            match futures::future::select(pending_initialize, provisional_published).await {
                futures::future::Either::Left((result, _)) => {
                    panic!("initialize completed before its body was released: {result:?}");
                }
                futures::future::Either::Right(((), pending_initialize)) => pending_initialize,
            }
        });

        // Exercise cancellation outside an active runtime. Dropping the armed
        // request must abort dispatch without erasing the provisional session
        // that an orderly close still owns.
        drop(pending_initialize);
        assert!(!transport.is_alive());
        assert_eq!(
            transport.wire_state().session_id.as_deref(),
            Some("sid-close-race"),
            "future drop must preserve the provisional cleanup candidate"
        );

        runtime.block_on(transport.close());
        assert_eq!(
            server.delete_count(),
            1,
            "close must await exactly one DELETE for the provisional session"
        );
        assert!(transport.wire_state().session_id.is_none());
    }

    #[test]
    fn streamable_http_failed_initialize_retry_preserves_session_for_close() {
        let malformed_body = "{";
        let server = ScriptedHttpServer::start(vec![
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nmcp-session-id: sid-malformed\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{malformed_body}",
                malformed_body.len()
            ),
            http_empty(204, "No Content"),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("HTTP transport");
        let runtime = runtime_for_tests();

        let first_error = runtime
            .block_on(transport.request(
                "initialize",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect_err("malformed initialize body must fail");
        assert!(first_error.to_string().contains("MCP_PROTOCOL"));
        assert!(!transport.is_alive());
        assert_eq!(
            transport.wire_state().session_id.as_deref(),
            Some("sid-malformed"),
            "the provisional session remains owned until close"
        );

        let retry_error = runtime
            .block_on(transport.request(
                "initialize",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect_err("closed transport must reject initialize retry");
        assert!(
            retry_error.to_string().contains("MCP_TRANSPORT_CLOSED"),
            "{retry_error}"
        );
        assert_eq!(
            transport.wire_state().session_id.as_deref(),
            Some("sid-malformed"),
            "rejected retry must not erase the cleanup candidate"
        );

        runtime.block_on(transport.close());
        assert!(transport.wire_state().session_id.is_none());
        assert_eq!(
            server.request_lines(),
            vec!["POST /mcp HTTP/1.1", "DELETE /mcp HTTP/1.1"],
            "failed initialize, rejected local retry, then exactly one DELETE"
        );
        let captured = server.captured();
        assert!(captured[1].0.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("Mcp-Session-Id") && value == "sid-malformed"
        }));
        assert!(captured[1].0.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("Mcp-Protocol-Version") && value == MCP_PROTOCOL_VERSION
        }));
    }

    #[test]
    fn streamable_http_reinitialize_rejects_without_abandoning_live_session() {
        let server = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-live"),
            http_empty(204, "No Content"),
        ]);
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("HTTP transport");
        let runtime = runtime_for_tests();

        runtime
            .block_on(transport.request(
                "initialize",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect("first initialize");
        let error = runtime
            .block_on(transport.request(
                "initialize",
                serde_json::json!({}),
                Duration::from_secs(5),
            ))
            .expect_err("an initialized transport must reject reinitialize");
        assert!(error.to_string().contains("MCP_PROTOCOL"), "{error}");
        assert!(transport.is_alive());
        assert_eq!(
            transport.wire_state().session_id.as_deref(),
            Some("sid-live"),
            "rejected reinitialize must preserve the live session"
        );

        runtime.block_on(transport.close());
        assert_eq!(
            server.request_lines(),
            vec!["POST /mcp HTTP/1.1", "DELETE /mcp HTTP/1.1"],
            "only the first initialize and orderly DELETE reach the server"
        );
    }

    #[test]
    fn streamable_http_get_404_fails_activation_and_retires_transport() {
        let server = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-expired"),
            http_empty(202, "Accepted"),
            http_empty(404, "Not Found"),
        ]);
        let transport =
            std::sync::Arc::new(HttpTransport::new(&server.url(), Vec::new()).expect("transport"));
        let runtime = runtime_for_tests();
        let error = runtime.block_on(async {
            transport
                .request("initialize", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("initialize");
            transport
                .notify("notifications/initialized", serde_json::json!({}))
                .await
                .expect("initialized notification");
            std::sync::Arc::clone(&transport)
                .activate()
                .await
                .expect_err("session-bearing GET 404 must fail activation")
        });
        assert!(error.to_string().contains("MCP_SESSION_EXPIRED"), "{error}");
        assert!(!transport.is_alive());
        assert_eq!(server.request_lines().len(), 3);
    }

    #[test]
    fn streamable_http_resumed_get_404_retires_current_session() {
        let first_stream = concat!(
            "id: stream-expired:1\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"server-ping\",\"method\":\"ping\"}\n\n",
        );
        let server = ScriptedHttpServer::start(vec![
            http_ok_with_session("__ECHO_ID__", initialize_success_body(), "sid-expired"),
            http_empty(202, "Accepted"),
            http_event_stream(first_stream),
            http_empty(202, "Accepted"),
            http_empty(404, "Not Found"),
        ]);
        let transport =
            std::sync::Arc::new(HttpTransport::new(&server.url(), Vec::new()).expect("transport"));
        let runtime = runtime_for_tests();
        runtime.block_on(async {
            transport
                .request("initialize", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("initialize");
            transport
                .notify("notifications/initialized", serde_json::json!({}))
                .await
                .expect("initialized notification");
            std::sync::Arc::clone(&transport)
                .activate()
                .await
                .expect("activate initial GET stream");
            wait_for_requests(&server, 5).await;
            for _ in 0..200 {
                if !transport.is_alive() {
                    return;
                }
                asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(10))
                    .await;
            }
            panic!("resumed GET 404 did not retire the current transport");
        });
        assert!(!transport.is_alive());
        assert_eq!(server.request_lines()[4], "GET /mcp HTTP/1.1");
    }

    #[test]
    fn drip_body_http_server_drop_and_finish_do_not_deadlock_without_client() {
        let started = std::time::Instant::now();
        {
            let _server = DripBodyHttpServer::start(404, "Not Found");
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "dropping an unused DripBodyHttpServer must wake accept instead of hanging"
        );

        let started = std::time::Instant::now();
        let server = DripBodyHttpServer::start(500, "Internal Server Error");
        assert_eq!(server.finish(), 0);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "finishing an unused DripBodyHttpServer must return 0 instead of hanging"
        );
    }

    #[test]
    fn streamable_http_get_404_ignores_drip_body() {
        let server = DripBodyHttpServer::start(404, "Not Found");
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-drip-get".to_string()),
                &serde_json::json!({"params": {}}),
            )
            .expect("capture session");
        let wire_state = transport.wire_state();
        let runtime = runtime_for_tests();
        let started_at = std::time::Instant::now();
        let opened = runtime
            .block_on(transport.open_event_stream(
                &wire_state,
                None,
                Some(Duration::from_millis(500)),
            ))
            .expect("classify GET 404");
        assert!(matches!(opened, HttpEventStreamOpen::SessionExpired));
        assert!(
            started_at.elapsed() < Duration::from_secs(1),
            "GET expiry classification waited for a non-semantic drip body"
        );
        assert_eq!(server.finish(), 1);
    }

    #[test]
    fn streamable_http_delete_error_has_absolute_deadline() {
        let server = DripBodyHttpServer::start(500, "Internal Server Error");
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("transport");
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-drip-delete".to_string()),
                &serde_json::json!({"params": {}}),
            )
            .expect("capture session");
        let started_at = std::time::Instant::now();
        let error = runtime_for_tests()
            .block_on(transport.send_session_delete_with_timeout(
                transport.wire_state(),
                Duration::from_millis(250),
            ))
            .expect_err("drip-fed DELETE error must hit its absolute deadline");
        assert!(error.to_string().contains("MCP_TRANSPORT_IO"), "{error}");
        assert!(
            started_at.elapsed() < Duration::from_secs(1),
            "DELETE exceeded its absolute close budget"
        );
        assert_eq!(server.finish(), 1);
    }

    #[test]
    fn streamable_http_unfinished_initialize_guard_aborts_without_cancellation() {
        let transport =
            HttpTransport::new("http://127.0.0.1:1/mcp", Vec::new()).expect("HTTP transport");
        {
            let _unfinished_initialize = PendingHttpRequest {
                transport: &transport,
                cancellation: None,
                runtime: None,
                armed: true,
            };
        }
        assert!(!transport.is_alive());
    }

    #[test]
    fn streamable_http_dropped_initialize_future_aborts_without_cancellation() {
        let server = DripBodyHttpServer::start(500, "Internal Server Error");
        let transport =
            std::sync::Arc::new(HttpTransport::new(&server.url(), Vec::new()).expect("transport"));
        let runtime = runtime_for_tests();
        runtime.block_on(async {
            let initialize = Box::pin(transport.request(
                "initialize",
                serde_json::json!({}),
                Duration::from_secs(5),
            ));
            let request_started = Box::pin(async {
                wait_for_flag(&server.request_received, "initialize request dispatch").await;
            });
            match futures::future::select(initialize, request_started).await {
                futures::future::Either::Left((result, _)) => {
                    panic!("initialize unexpectedly completed: {result:?}");
                }
                futures::future::Either::Right(((), pending_initialize)) => {
                    drop(pending_initialize);
                }
            }
            asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(50)).await;
        });
        assert!(!transport.is_alive());
        assert_eq!(
            server.finish(),
            1,
            "initialize has no request id, so dropping it must not emit notifications/cancelled"
        );
    }

    #[test]
    fn streamable_http_dropped_initialized_future_aborts_without_cancellation() {
        let server = DripBodyHttpServer::start(500, "Internal Server Error");
        let transport =
            std::sync::Arc::new(HttpTransport::new(&server.url(), Vec::new()).expect("transport"));
        transport
            .capture_initialize_state(
                &initialize_success_body(),
                Some("sid-initialized-drop".to_string()),
                &serde_json::json!({"params": {}}),
            )
            .expect("capture initialized session");
        let runtime = runtime_for_tests();
        runtime.block_on(async {
            let initialized =
                Box::pin(transport.notify("notifications/initialized", serde_json::json!({})));
            let request_started = Box::pin(async {
                wait_for_flag(
                    &server.request_received,
                    "initialized notification dispatch",
                )
                .await;
            });
            match futures::future::select(initialized, request_started).await {
                futures::future::Either::Left((result, _)) => {
                    panic!("initialized notification unexpectedly completed: {result:?}");
                }
                futures::future::Either::Right(((), pending_initialized)) => {
                    drop(pending_initialized);
                }
            }
            asupersync::time::sleep(asupersync::time::wall_now(), Duration::from_millis(50)).await;
        });
        assert!(!transport.is_alive());
        assert_eq!(
            server.finish(),
            1,
            "notifications have no request id, so dropping initialized must not emit cancellation"
        );
    }

    /// Once an HTTP request has reached a response stream, its absolute timeout
    /// sends notifications/cancelled with the exact request id and retires
    /// the indeterminate session instead of allowing another call.
    #[test]
    fn streamable_http_timeout_cancels_and_retires_session() {
        let server = CancellationHttpServer::start();
        let transport = HttpTransport::new(&server.url(), Vec::new()).expect("HTTP transport");
        let runtime = runtime_for_tests();
        runtime.block_on(async {
            transport
                .request("initialize", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("initialize");
            let started_at = std::time::Instant::now();
            let error = transport
                .request(
                    "tools/call",
                    serde_json::json!({"name": "slow", "arguments": {}}),
                    Duration::from_millis(250),
                )
                .await
                .expect_err("absolute timeout must fail the request");
            assert!(error.to_string().contains("MCP_TRANSPORT_IO"), "{error}");
            assert!(
                started_at.elapsed() < Duration::from_secs(2),
                "active SSE drip traffic must not extend the logical request deadline"
            );
            wait_for_flag(&server.cancellation_received, "timeout cancellation").await;
        });
        assert!(!transport.is_alive());
        let captured = server.captured();
        assert_eq!(captured.len(), 3, "initialize, request, cancellation");
        let request_id = serde_json::from_str::<Value>(&captured[1].1)
            .expect("request JSON")
            .get("id")
            .cloned()
            .expect("request id");
        let cancellation: Value = serde_json::from_str(&captured[2].1).expect("cancellation JSON");
        assert_eq!(cancellation["method"], "notifications/cancelled");
        assert_eq!(cancellation["params"]["requestId"], request_id);
        assert!(captured[2].0.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("Mcp-Session-Id") && value == "sid-cancel"
        }));
    }

    /// Dropping the in-flight request future follows the same safety rule as
    /// an explicit timeout: cancellation is dispatched from owned state and
    /// the original transport becomes permanently unusable.
    #[test]
    fn streamable_http_future_drop_cancels_and_retires_session() {
        let server = CancellationHttpServer::start();
        let transport = std::sync::Arc::new(
            HttpTransport::new(&server.url(), Vec::new()).expect("HTTP transport"),
        );
        let runtime = runtime_for_tests();
        runtime.block_on(async {
            transport
                .request("initialize", serde_json::json!({}), Duration::from_secs(5))
                .await
                .expect("initialize");

            let request = Box::pin(transport.request(
                "tools/call",
                serde_json::json!({"name": "slow", "arguments": {}}),
                Duration::from_secs(5),
            ));
            let request_started = Box::pin(async {
                wait_for_flag(&server.slow_started, "slow request dispatch").await;
            });
            match futures::future::select(request, request_started).await {
                futures::future::Either::Left((result, _)) => {
                    panic!("slow request unexpectedly completed: {result:?}");
                }
                futures::future::Either::Right(((), pending_request)) => {
                    drop(pending_request);
                }
            }
            wait_for_flag(&server.cancellation_received, "drop cancellation").await;
        });
        assert!(!transport.is_alive());
        let captured = server.captured();
        assert_eq!(captured.len(), 3, "initialize, request, cancellation");
        let request_id = serde_json::from_str::<Value>(&captured[1].1)
            .expect("request JSON")
            .get("id")
            .cloned()
            .expect("request id");
        let cancellation: Value = serde_json::from_str(&captured[2].1).expect("cancellation JSON");
        assert_eq!(cancellation["params"]["requestId"], request_id);
    }
}
