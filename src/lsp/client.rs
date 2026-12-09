//! LSP initialization, synchronized document versions, requests and diagnostics.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

use super::jsonrpc::{JsonRpcClient, TransportError};
use crate::agent_cx::AgentCx;
use crate::error::{Error, Result};

mod document_sync;
mod file_uri;
mod pull_diagnostics;
mod request;
#[cfg(test)]
mod test_server;
pub(in crate::lsp) mod workspace;
pub use file_uri::{path_to_uri, try_path_to_uri, uri_to_path};

const WAIT_TICK: Duration = Duration::from_millis(10);
const WARMUP_RETRY_CADENCE: Duration = Duration::from_millis(250);
const WARMUP_EMPTY_RESULT_WINDOW: Duration = Duration::from_secs(180);

fn is_warmup_empty_retryable(method: &str) -> bool {
    matches!(
        method,
        "textDocument/definition"
            | "textDocument/typeDefinition"
            | "textDocument/implementation"
            | "textDocument/references"
            | "textDocument/hover"
            | "textDocument/prepareRename"
            | "textDocument/rename"
            | "workspace/willRenameFiles"
    )
}

fn is_empty_result(value: &Value) -> bool {
    if value.is_null() {
        return true;
    }
    match value {
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => {
            map.is_empty()
                || ((map.contains_key("changes") || map.contains_key("documentChanges"))
                    && map
                        .get("changes")
                        .and_then(Value::as_object)
                        .is_none_or(serde_json::Map::is_empty)
                    && map
                        .get("documentChanges")
                        .and_then(Value::as_array)
                        .is_none_or(Vec::is_empty))
        }
        _ => false,
    }
}

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_DIAGNOSTICS_WAIT: Duration = Duration::from_millis(2000);

#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LspCallError {
    Timeout { timeout_ms: u64 },
    Cancelled,
    Transport(TransportError),
}

impl LspCallError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Timeout { .. } => "LSP_TIMEOUT",
            Self::Cancelled => "LSP_CANCELLED",
            Self::Transport(err) => err.code(),
        }
    }

    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Timeout { timeout_ms } => format!("request timed out after {timeout_ms} ms"),
            Self::Cancelled => "cancelled by ambient context".to_string(),
            Self::Transport(err) => err.message(),
        }
    }
}

impl From<LspCallError> for Error {
    fn from(err: LspCallError) -> Self {
        Self::tool("lsp", format!("[{}] {}", err.code(), err.message()))
    }
}

fn content_hash(content: &str) -> u64 {
    super::text::content_hash_for_drift(content)
}

/// A request-time view used to reject edits against a different document version.
#[derive(Debug, Clone, Copy)]
pub struct DocumentSnapshot {
    pub version: u64,
    pub hash: u64,
}

#[derive(Debug, Clone)]
struct OpenDoc {
    version: u64,
    disk_hash: u64,
    language_id: String,
    text: std::sync::Arc<str>,
    opened: bool,
    // Accepted pushes or peer changes for this document incarnation. An
    // exhausted counter never authorizes a pull, so saturation cannot make
    // old output current.
    push_generation: u64,
    // A peer changed after this document's last wire revision. Even a push
    // matching our version may describe the previous dependency context.
    diagnostic_context_stale: bool,
    // Retained across edits to the same open document so quick fixes can wait
    // for a replacement report without blocking servers that never push one.
    has_pushed_diagnostics: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ServerCapabilities {
    pub raw: Value,
    pub will_rename_files: bool,
    pub sync_kind: u64,
    pub server_name: Option<String>,
}

pub struct LspClient {
    rpc: JsonRpcClient,
    workspace: std::sync::Arc<workspace::Workspace>,
    root: PathBuf,
    root_uri: String,
    open_docs: Mutex<HashMap<String, OpenDoc>>,
    diagnostics: Mutex<HashMap<String, Vec<Value>>>,
    // Serialize draining and applying notifications, retaining the loss
    // generation so older queued reports cannot restore invalidated state.
    notification_generation: Mutex<u64>,
    // Request-owned fragments share the ordered notification router; snapshot
    // readers must not silently consume another caller's partial results.
    partial_results: Mutex<request::PartialResults>,
    pull_reports: Mutex<pull_diagnostics::ReportCache>,
    request_lane: std::sync::Arc<asupersync::sync::Mutex<()>>,
    capabilities: Mutex<ServerCapabilities>,
    connected_at: std::time::Instant,
    pub(in crate::lsp) quiescent: std::sync::atomic::AtomicBool,
    // Never reuse version 1 after closing/reopening a file. Delayed versioned
    // edits must not accidentally match a new incarnation of that document.
    next_document_version: AtomicU64,
}

impl LspClient {
    #[allow(clippy::too_many_lines)]
    pub async fn connect(
        command: &str,
        args: &[String],
        env: &[(String, String)],
        root: &Path,
        initialization_options: Option<&Value>,
        settings: Option<&Value>,
        timeout: Duration,
    ) -> Result<Self> {
        // Reject invalid configured settings before a server can run. The
        // same snapshot answers reverse requests during initialize, then is
        // pushed only after initialized, as required by the protocol.
        let budget = request::RequestBudget::new(timeout);
        let settings = settings.map(workspace::Settings::parse).transpose()?;
        if settings.is_some() {
            crate::lsp::refactor_preview::check_owner(&AgentCx::for_current_or_request())?;
        }
        budget.remaining()?;
        // Resolve the workspace before spawning; never send an ambiguous or
        // relative native path as the server's document root.
        let root = root.canonicalize()?;
        let root_uri = try_path_to_uri(&root)?;
        let workspace =
            std::sync::Arc::new(workspace::Workspace::new(&root_uri, settings.as_ref())?);
        let rpc = JsonRpcClient::spawn(command, args, env, &root)?;
        let client = Self {
            rpc,
            workspace,
            root,
            root_uri: root_uri.clone(),
            open_docs: Mutex::new(HashMap::new()),
            diagnostics: Mutex::new(HashMap::new()),
            notification_generation: Mutex::new(0),
            partial_results: Mutex::new(request::PartialResults::default()),
            pull_reports: Mutex::new(pull_diagnostics::ReportCache::default()),
            request_lane: std::sync::Arc::new(asupersync::sync::Mutex::new(())),
            capabilities: Mutex::new(ServerCapabilities::default()),
            connected_at: std::time::Instant::now(),
            quiescent: std::sync::atomic::AtomicBool::new(false),
            next_document_version: AtomicU64::new(1),
        };
        // A server may ask for workspace data while initialize is pending.
        // Install the service before posting that request, not at first edit.
        client.set_server_request_handler(std::sync::Arc::new(|_, _| None));
        let mut params = serde_json::json!({
            "processId":std::process::id(),"rootUri":root_uri,
            "workspaceFolders":[{"uri":root_uri,"name":"workspace"}],
            "clientInfo":{"name":"pi_agent_rust","version":crate::platform::VERSION},
            "capabilities":{
                "general":{"positionEncodings":["utf-16"]},
                "textDocument":{
                    "synchronization":{"didSave":true,"dynamicRegistration":false},
                    "publishDiagnostics":{"relatedInformation":true,"versionSupport":true},
                    "diagnostic":{"dynamicRegistration":false,"relatedDocumentSupport":false},
                    "hover":{"contentFormat":["markdown","plaintext"]},
                    "inlayHint":{
                        "dynamicRegistration":false,
                        "resolveSupport":{"properties":["tooltip","label.tooltip","label.location"]}
                    },
                    "signatureHelp":{
                        "dynamicRegistration":false,"contextSupport":true,
                        "signatureInformation":{
                            "documentationFormat":["markdown","plaintext"],
                            "parameterInformation":{"labelOffsetSupport":true},
                            "activeParameterSupport":true
                        }
                    },
                    "completion":{
                        "dynamicRegistration":false,"contextSupport":true,"insertTextMode":1,
                        "completionItem":{
                            "snippetSupport":true,"insertReplaceSupport":true,
                            "documentationFormat":["markdown","plaintext"],
                            "insertTextModeSupport":{"valueSet":[1,2]},
                            "resolveSupport":{"properties":["detail","documentation","additionalTextEdits"]}
                        },
                        "completionList":{"itemDefaults":["editRange","insertTextFormat","insertTextMode","data"]}
                    },
                    "definition":{"linkSupport":true},"typeDefinition":{"linkSupport":true},
                    "implementation":{"linkSupport":true},"references":{},
                    "callHierarchy":{"dynamicRegistration":false},
                    "typeHierarchy":{"dynamicRegistration":false},
                    "documentSymbol":{"hierarchicalDocumentSymbolSupport":true},
                    "rename":{"prepareSupport":true,"honorsChangeAnnotations":true},
                    "codeAction":{
                        "dynamicRegistration":false,"dataSupport":true,
                        "disabledSupport":true,"isPreferredSupport":true,
                        "honorsChangeAnnotations":true,
                        "codeActionLiteralSupport":{"codeActionKind":{"valueSet":[
                            "quickfix","refactor","refactor.extract","refactor.inline","refactor.rewrite","source"
                        ]}},
                        "resolveSupport":{"properties":["edit"]}
                    }
                },
                "workspace":{
                    "configuration":true,
                    "didChangeConfiguration":{"dynamicRegistration":false},
                    "diagnostics":{"refreshSupport":false},
                    "applyEdit":true,"workspaceEdit":{
                        "documentChanges":true,"resourceOperations":["create","rename","delete"],
                        "changeAnnotationSupport":{"groupsOnLabel":false}
                    },
                    "symbol":{
                        "dynamicRegistration":false,
                        "symbolKind":{"valueSet":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26]},
                        "tagSupport":{"valueSet":[1]},
                        "resolveSupport":{"properties":["location.range"]}
                    },"workspaceFolders":true,
                    "fileOperations":{"didRename":true,"willRename":true}
                },
                "window":{"workDoneProgress":true},
                "experimental":{"serverStatusNotification":true}
            }
        });
        if let Some(options) = initialization_options {
            params["initializationOptions"] = options.clone();
        }
        let result = client
            .call("initialize", params, budget.remaining()?)
            .await
            .map_err(|err| {
                client.rpc.kill();
                Error::from(err)
            })?;
        let caps = result.get("capabilities").cloned().unwrap_or(Value::Null);
        let will_rename_files = caps
            .pointer("/workspace/fileOperations/willRenameFiles")
            .is_some();
        let sync_kind = document_sync::SyncPolicy::parse(&caps)
            .inspect_err(|_| {
                client.rpc.kill();
            })?
            .change;
        let server_name = result
            .get("serverInfo")
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string);
        *Self::lock(&client.capabilities) = ServerCapabilities {
            raw: caps,
            will_rename_files,
            sync_kind,
            server_name,
        };
        client
            .rpc
            .notify("initialized", serde_json::json!({}))
            .map_err(|err| Error::tool("lsp", format!("[LSP_TRANSPORT_IO] {}", err.message())))?;
        if let Some(settings) = settings {
            client
                .set_workspace_settings_with_timeout(&settings, budget.remaining()?)
                .await?;
        }
        Ok(client)
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn capabilities(&self) -> ServerCapabilities {
        Self::lock(&self.capabilities).clone()
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.rpc.is_alive() && !self.rpc.child_exited()
    }

    #[must_use]
    pub fn stderr_tail(&self) -> String {
        self.rpc.stderr_tail()
    }

    #[must_use]
    pub fn dropped_notifications(&self) -> u64 {
        self.rpc.dropped_notifications()
    }

    #[must_use]
    pub fn diagnostics_snapshot(&self) -> HashMap<String, Vec<Value>> {
        self.poll_notifications();
        Self::lock(&self.diagnostics).clone()
    }

    pub(in crate::lsp) async fn cached_code_action_diagnostics(
        &self,
        uri: &str,
        wait_for_replacement: bool,
        timeout: Duration,
    ) -> Result<Vec<Value>> {
        let budget = request::RequestBudget::new(timeout);
        loop {
            budget.remaining()?;
            self.poll_notifications();
            if !self.is_alive() {
                return Err(Error::tool(
                    "lsp",
                    "[LSP_TRANSPORT_CLOSED] diagnostic connection closed",
                ));
            }
            {
                let docs = Self::lock(&self.open_docs);
                let document = docs.get(uri).ok_or_else(|| {
                    Error::tool(
                        "lsp",
                        "[LSP_DIAGNOSTIC_STALE] code action document was closed",
                    )
                })?;
                if let Some(report) = Self::lock(&self.diagnostics).get(uri) {
                    return Ok(report.clone());
                }
                if !wait_for_replacement || !document.has_pushed_diagnostics {
                    return Ok(Vec::new());
                }
            }
            // The previous report was invalidated. An explicit empty push
            // completes the wait just as a nonempty replacement does.
            budget.pause(WAIT_TICK).await?;
        }
    }

    #[must_use]
    pub fn open_document_count(&self) -> usize {
        Self::lock(&self.open_docs).len()
    }

    #[must_use]
    pub fn document_snapshots(&self) -> HashMap<PathBuf, DocumentSnapshot> {
        Self::lock(&self.open_docs)
            .iter()
            .filter(|(_, doc)| doc.version != 0)
            .filter_map(|(uri, doc)| {
                uri_to_path(uri).map(|path| {
                    (
                        path,
                        DocumentSnapshot {
                            version: doc.version,
                            hash: doc.disk_hash,
                        },
                    )
                })
            })
            .collect()
    }

    /// Immutable identity of the current local document incarnation. Keeping
    /// this Arc lets a read workflow detect close/reopen even without a wire
    /// version. Callers retaining it must bound their own source working set.
    pub(in crate::lsp) fn synchronized_text(&self, uri: &str) -> Option<std::sync::Arc<str>> {
        let uri = file_uri::normalize_uri(uri)?;
        Self::lock(&self.open_docs)
            .get(&uri)
            .map(|document| std::sync::Arc::clone(&document.text))
    }

    // The generation guard covers the whole drain-and-apply, so a concurrent
    // poller cannot publish an older batch after a newer one was applied.
    #[allow(clippy::significant_drop_tightening)]
    pub fn poll_notifications(&self) {
        // Hold one owner across drain and apply: concurrent callers must not
        // publish an earlier batch after a newer one was already applied.
        let mut generation = Self::lock(&self.notification_generation);
        self.observe_notification_loss(&mut generation, self.rpc.dropped_notifications());
        for notification in self.rpc.drain_notifications() {
            if notification.dropped_before < *generation {
                continue;
            }
            self.observe_notification_loss(&mut generation, notification.dropped_before);
            if notification.method == "$/progress" {
                Self::lock(&self.partial_results).accept(notification.params);
            } else if notification.method == "textDocument/publishDiagnostics" {
                self.accept_diagnostics(&notification.params);
            } else if notification.method == "experimental/serverStatus"
                && let Some(quiescent) = notification
                    .params
                    .get("quiescent")
                    .and_then(Value::as_bool)
            {
                self.quiescent.store(quiescent, Ordering::SeqCst);
            }
        }
        // A producer can overflow while this batch is being consumed. None
        // of the reports before that gap can remain evidence of a clean file.
        self.observe_notification_loss(&mut generation, self.rpc.dropped_notifications());
    }

    fn observe_notification_loss(&self, generation: &mut u64, dropped: u64) {
        if dropped > *generation {
            Self::lock(&self.diagnostics).clear();
            self.quiescent.store(false, Ordering::SeqCst);
            *generation = dropped;
            // Retain pull_reports: a later pull sends its exact previous
            // resultId and requires a fresh full/unchanged server response
            // tied to the current document and latest request. Clearing the
            // visible cache alone makes push-only readers report unknown
            // until a new report arrives; it never manufactures zero issues.
        }
    }

    pub async fn wait_for_diagnostics(&self, uri: &str, wait: Duration) -> bool {
        let Some(uri) = file_uri::normalize_uri(uri) else {
            return false;
        };
        if self.has_pull_diagnostics() && !wait.is_zero() {
            return self.refresh_document_diagnostics(&uri, wait).await.is_ok();
        }
        let cx = AgentCx::for_current_or_request();
        let start = cx
            .cx()
            .timer_driver()
            .map_or_else(asupersync::time::wall_now, |timer| timer.now());
        loop {
            if cx.checkpoint().is_err() || !self.is_alive() {
                return false;
            }
            self.poll_notifications();
            {
                let cache = Self::lock(&self.diagnostics);
                if let Some(diags) = cache.get(&uri) {
                    let settled = !diags.is_empty()
                        || self.quiescent.load(Ordering::SeqCst)
                        || self.connected_at.elapsed() >= WARMUP_EMPTY_RESULT_WINDOW;
                    if settled {
                        return true;
                    }
                }
            }
            let now = cx
                .cx()
                .timer_driver()
                .map_or_else(asupersync::time::wall_now, |timer| timer.now());
            if Duration::from_nanos(now.duration_since(start)) >= wait {
                return Self::lock(&self.diagnostics).contains_key(&uri);
            }
            let remaining = wait.saturating_sub(Duration::from_nanos(now.duration_since(start)));
            cx.time().sleep(WAIT_TICK.min(remaining)).await;
        }
    }

    pub async fn stop(&self) {
        let _ = self.call("shutdown", Value::Null, SHUTDOWN_TIMEOUT).await;
        self.rpc.shutdown();
    }

    pub fn kill(&self) {
        self.rpc.kill();
    }

    pub fn set_server_request_handler(&self, handler: super::jsonrpc::ServerRequestHandler) {
        // Reserved workspace services survive installation/replacement of an
        // application's applyEdit handler and cannot be overridden by it.
        let workspace = std::sync::Arc::clone(&self.workspace);
        self.rpc
            .set_server_request_responder(std::sync::Arc::new(move |method, params| {
                workspace
                    .respond(method, params)
                    .or_else(|| handler(method, params).map(Ok))
            }));
    }

    pub fn call_no_wait_notify(
        &self,
        method: &str,
        params: Value,
    ) -> std::result::Result<(), TransportError> {
        self.rpc.notify(method, params)
    }
}

#[must_use]
pub fn parse_locations(result: &Value) -> Vec<(String, super::text::Range)> {
    let mut out = Vec::new();
    let items: Vec<&Value> = match result {
        Value::Array(items) => items.iter().collect(),
        single @ Value::Object(_) => vec![single],
        _ => return out,
    };
    for item in items {
        let (uri, range) = if let Some(uri) = item.get("targetUri").and_then(Value::as_str) {
            (
                uri,
                item.get("targetSelectionRange")
                    .or_else(|| item.get("targetRange")),
            )
        } else {
            let Some(uri) = item.get("uri").and_then(Value::as_str) else {
                continue;
            };
            (uri, item.get("range"))
        };
        if let Some(range) = range.and_then(|r| serde_json::from_value(r.clone()).ok()) {
            out.push((uri.to_string(), range));
        }
    }
    out
}

fn marked_string_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => map.get("value").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

#[must_use]
pub fn hover_to_text(result: &Value) -> Option<String> {
    let contents = result.get("contents")?;
    match contents {
        Value::Array(items) => {
            let parts: Vec<_> = items.iter().filter_map(marked_string_text).collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n\n"))
            }
        }
        single => marked_string_text(single),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn uri_roundtrip_plain() {
        let path = PathBuf::from("/tmp/workspace/src/main.rs");
        let uri = path_to_uri(&path);
        assert_eq!(uri, "file:///tmp/workspace/src/main.rs");
        assert_eq!(uri_to_path(&uri), Some(path));
    }

    #[test]
    #[cfg(unix)]
    fn uri_encodes_specials() {
        let path = PathBuf::from("/tmp/my project/fi#1?.rs");
        let uri = path_to_uri(&path);
        assert_eq!(uri, "file:///tmp/my%20project/fi%231%3F.rs");
        assert_eq!(uri_to_path(&uri), Some(path));
    }

    #[test]
    fn uri_rejects_non_file() {
        assert_eq!(uri_to_path("https://example.com/x"), None);
    }

    #[test]
    fn parse_locations_handles_all_shapes() {
        let single = serde_json::json!({"uri":"file:///a.rs","range":{"start":{"line":1,"character":2},"end":{"line":1,"character":5}}});
        let got = parse_locations(&single);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "file:///a.rs");
        assert_eq!(got[0].1.start.line, 1);
        assert_eq!(parse_locations(&serde_json::json!([single])).len(), 1);
        let link = serde_json::json!({"targetUri":"file:///b.rs","targetRange":{"start":{"line":0,"character":0},"end":{"line":0,"character":3}},"targetSelectionRange":{"start":{"line":0,"character":1},"end":{"line":0,"character":2}}});
        let got = parse_locations(&link);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "file:///b.rs");
        assert_eq!(got[0].1.start.character, 1);
        assert!(parse_locations(&Value::Null).is_empty());
        assert!(parse_locations(&serde_json::json!(42)).is_empty());
    }

    #[test]
    fn hover_text_handles_markup_and_marked() {
        let markup =
            serde_json::json!({"contents":{"kind":"markdown","value":"```rust\nfn x()\n```"}});
        assert_eq!(
            hover_to_text(&markup),
            Some("```rust\nfn x()\n```".to_string())
        );
        let marked =
            serde_json::json!({"contents":[{"language":"rust","value":"fn x()"},"docs here"]});
        assert_eq!(
            hover_to_text(&marked),
            Some("fn x()\n\ndocs here".to_string())
        );
        assert_eq!(hover_to_text(&serde_json::json!({})), None);
    }

    #[test]
    fn command_errors_are_not_warmup_retries() {
        assert!(!is_warmup_empty_retryable("workspace/executeCommand"));
        assert!(!is_warmup_empty_retryable("codeAction/resolve"));
        assert!(is_warmup_empty_retryable("textDocument/definition"));
        assert!(is_warmup_empty_retryable("workspace/willRenameFiles"));
    }

    #[test]
    fn notification_overflow_invalidates_clean_reports_and_recovers() {
        let temp = tempfile::tempdir().expect("workspace");
        let path = temp.path().join("source.rs");
        std::fs::write(&path, "fn main() {}\n").expect("source");
        let Some(peer) =
            test_server::Fixture::connect(temp.path(), serde_json::json!({"textDocumentSync": 1}))
        else {
            return;
        };
        let uri = peer.client.ensure_synced(&path, "rust").expect("document");
        let snapshots = peer.client.document_snapshots();
        let version = snapshots.values().next().expect("synced snapshot").version;
        let clean = serde_json::json!({
            "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
            "params": {"uri": uri, "version": version, "diagnostics": []}
        });
        let settled = serde_json::json!({
            "jsonrpc": "2.0", "method": "experimental/serverStatus",
            "params": {"quiescent": true}
        });
        peer.notifications(&[clean.clone(), settled.clone()]);
        assert!(
            peer.runtime
                .block_on(peer.client.document_diagnostics(&uri, Duration::ZERO))
                .expect("explicit initial clean report")
                .is_empty()
        );
        let diagnostic = serde_json::json!({
            "message": "dependency now fails", "severity": 1,
            "range": {"start": {"line": 0, "character": 0},
                      "end": {"line": 0, "character": 1}}
        });
        let failed = serde_json::json!({
            "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
            "params": {"uri": uri, "version": version, "diagnostics": [diagnostic]}
        });
        // Keep both an old clean report and old quiescence in the backlog.
        // The final error report must overflow the production queue without
        // any client drain until the peer's following response acknowledges it.
        let mut flood = vec![clean.clone(), settled.clone()];
        flood.resize(
            1024,
            serde_json::json!({
                "jsonrpc": "2.0", "method": "window/logMessage",
                "params": {"type": 3, "message": "server is analyzing"}
            }),
        );
        flood.push(failed.clone());
        peer.notifications(&flood);
        assert_eq!(peer.client.dropped_notifications(), 1);
        assert!(peer.client.diagnostics_snapshot().is_empty());
        assert!(!peer.client.quiescent.load(Ordering::SeqCst));
        let error = peer
            .runtime
            .block_on(peer.client.document_diagnostics(&uri, Duration::ZERO))
            .expect_err("a lost report must not preserve a clean result");
        assert!(error.to_string().contains("LSP_DIAGNOSTICS_PENDING"));
        assert!(peer.client.is_alive());

        peer.notifications(&[failed]);
        assert_eq!(
            peer.runtime
                .block_on(peer.client.document_diagnostics(&uri, Duration::ZERO))
                .expect("fresh error report"),
            vec![diagnostic]
        );
        peer.notifications(&[clean, settled]);
        assert!(
            peer.runtime
                .block_on(peer.client.document_diagnostics(&uri, Duration::ZERO))
                .expect("fresh explicit clean report")
                .is_empty()
        );
        assert_eq!(
            peer.runtime
                .block_on(
                    peer.client
                        .call("test/success", Value::Null, Duration::from_secs(5))
                )
                .expect("unrelated requests remain usable"),
            serde_json::json!({"ok": true})
        );
        assert_eq!(peer.client.dropped_notifications(), 1);
        assert!(peer.client.is_alive());
    }

    fn workspace_peer(root: &Path) -> Option<test_server::Fixture> {
        test_server::Fixture::connect(
            root,
            serde_json::json!({"diagnosticProvider": {
                "interFileDependencies": true, "workspaceDiagnostics": true
            }}),
        )
    }

    #[test]
    fn workspace_diagnostic_handshake_advertises_pull_but_not_automatic_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let Some(peer) = workspace_peer(temp.path()) else {
            return;
        };
        let frames = peer.frames();
        let initialize = frames
            .iter()
            .find(|frame| frame["method"] == "initialize")
            .unwrap();
        assert_eq!(
            initialize["params"]["capabilities"]["workspace"]["diagnostics"],
            serde_json::json!({"refreshSupport": false})
        );
        assert_eq!(
            initialize["params"]["capabilities"]["textDocument"]["diagnostic"]["dynamicRegistration"],
            false
        );
    }

    #[test]
    fn workspace_pull_cancelled_owner_never_posts_a_request() {
        let temp = tempfile::tempdir().unwrap();
        let Some(peer) = workspace_peer(temp.path()) else {
            return;
        };
        let owner = AgentCx::for_request();
        owner.cancel_with(asupersync::types::CancelKind::User, Some("test cancelled"));
        let error = peer
            .runtime
            .block_on(owner.with_current(peer.client.workspace_diagnostics(Duration::from_secs(5))))
            .unwrap_err();
        assert!(error.to_string().contains("LSP_CANCELLED"), "{error}");
        assert!(
            !peer
                .frames()
                .iter()
                .any(|frame| frame["method"] == "workspace/diagnostic")
        );
        assert!(peer.client.is_alive());
    }

    #[test]
    fn abandoned_written_workspace_pull_cancels_once_and_releases_the_request_lane() {
        let temp = tempfile::tempdir().unwrap();
        let Some(peer) = workspace_peer(temp.path()) else {
            return;
        };
        peer.configure(serde_json::json!({"workspace/diagnostic": [{"hold": true}]}));
        peer.runtime.block_on(async {
            let mut request = Box::pin(peer.client.workspace_diagnostics(Duration::from_secs(30)));
            assert!(futures::poll!(request.as_mut()).is_pending());
            // The first pending poll proves only queue admission. Obtain a
            // real peer acknowledgement using an independent transport slot
            // before dropping the owner of the written workspace request.
            let (id, response) = peer.client.rpc.request("test/frames", Value::Null).unwrap();
            let observed =
                crate::lsp::jsonrpc::await_completion(response, Duration::from_secs(5), || {
                    peer.client.rpc.cancel_request(id);
                })
                .await
                .expect("peer observation arrived")
                .expect("peer observation succeeded");
            assert!(
                observed
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|frame| frame["method"] == "workspace/diagnostic")
            );
            drop(request);
            assert_eq!(
                peer.client
                    .call("test/success", Value::Null, Duration::from_secs(5))
                    .await
                    .unwrap(),
                serde_json::json!({"ok": true})
            );
        });
        let frames = peer.frames();
        let posted = frames
            .iter()
            .position(|frame| frame["method"] == "workspace/diagnostic")
            .unwrap();
        let cancelled = frames
            .iter()
            .position(|frame| frame["method"] == "$/cancelRequest")
            .unwrap();
        let successor = frames
            .iter()
            .position(|frame| frame["method"] == "test/success")
            .unwrap();
        assert!(posted < cancelled && cancelled < successor);
        assert_eq!(frames[cancelled]["params"]["id"], frames[posted]["id"]);
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame["method"] == "$/cancelRequest")
                .count(),
            1
        );
        assert!(peer.client.diagnostics_snapshot().is_empty());
        assert!(peer.client.is_alive());
    }
}
