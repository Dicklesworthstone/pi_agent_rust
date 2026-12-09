# SDK Cookbook and Migration Guide

This guide is for teams embedding Pi as a Rust library. The Rust SDK provides
idiomatic Rust APIs for Pi's core embedding workflows, using Rust-native
patterns such as `Result` types and structured concurrency.

**Note**: This SDK is an idiomatic, OMP-inspired Rust library for embedding Pi —
not a legacy TypeScript Pi drop-in equivalent. Supported behavior is governed by
the documented `pi::sdk` SemVer surface and the authoritative DSR quality gate
(`AGENTS.md`); historical drop-in certification artifacts under `docs/contracts/`
and `docs/evidence/` are retired records, not active release gates.

## Install

```toml
[dependencies]
pi = { package = "pi_agent_rust", version = "0.9.0" }
futures = "0.3"
```

When developing against a local checkout, replace `version = "0.9.0"` with
`path = "/path/to/pi_agent_rust"` while retaining `package = "pi_agent_rust"`.

### `recursion_limit` notes (post-type-erasure)

Following type erasure of extension manager and WASM runtime futures
(`WasmExtensionHandle` and `JsExtensionRuntimeHandle`), standard SDK consumers
and `examples/basic_sdk.rs` compile cleanly at `rustc`'s default
`recursion_limit = 128`. If your crate nests Pi session futures inside deep
custom combinators or trait adapters and hits `overflow evaluating the
requirement ...: std::marker::Send` (or a `recursion_depth_exceeding_limit`
lint under `-D warnings`), add `#![recursion_limit = "256"]` at your crate root
because `recursion_limit` is per-crate and is not inherited from dependencies.

## SemVer Surface

The supported library surface is the crate root aliases `pi::Error`,
`pi::PiResult`, and the `pi::sdk` module. Other root modules carry
`#[doc(hidden)]` as implementation details for the CLI, examples, and
in-repository tests; they are excluded from the supported API documentation and
may change without SemVer guarantees.

GitHub Actions is permanently disabled for this repository (`docs/releasing.md`);
SemVer compatibility for `pi::sdk` is audited locally (`cargo-semver-checks`) and
gated through the Doodlestein Self-Releaser (`dsr`) quality and release lane.
An incompatible change
to a stable item requires a SemVer-incompatible bump (`0.y` to `0.(y+1)` before
1.0, or a major-version bump after 1.0). Only semver-compatible additions
remain compatible; adding public enum variants or required struct fields can
be breaking for Rust consumers.

### Stability Annotations

| Item | Stability | Notes |
| --- | --- | --- |
| `pi::Error` | Stable | Crate-root error type alias target. |
| `pi::PiResult` | Stable | Crate-root result alias for `pi::Error`. |
| `pi::sdk::{Error, Result}` | Stable | SDK error/result exports. |
| `pi::sdk::{AbortHandle, AbortSignal}` | Stable | Prompt cancellation handles. |
| `pi::sdk::{Agent, AgentConfig, AgentEvent, AgentSession, QueueMode}` | Stable | In-process agent/session integration exports. |
| `pi::sdk::{AssistantMessage, ContentBlock, Cost, CustomMessage, ImageContent, MediaContent, Message, StopDetails, StopReason, StreamEvent, TextContent, ThinkingContent, ToolCall, ToolResultMessage, Usage, UserContent, UserMessage}` | Stable | Message, content, streaming, and accounting model types. |
| `pi::sdk::{Config, ExtensionManager, ExtensionPolicy, ExtensionRegion, Session, ThinkingLevel}` | Stable | Configuration, extension, session, and thinking-control exports. |
| `pi::sdk::{InputType, Model, ModelCost, Provider, ProviderCapabilities, ProviderContext, ProviderThinkingBudgets, StreamOptions, ToolDef}` | Stable | Provider integration and capability metadata exports. |
| `pi::sdk::{ModelEntry, ModelRegistry}` | Stable | Model registry exports. |
| `pi::sdk::{Tool, ToolDefinition, ToolOutput, ToolRegistry, ToolUpdate}` | Stable | Tool integration exports. |
| `pi::sdk::BUILTIN_TOOL_NAMES` | Stable | Canonical default non-delegating tool-name inventory; opt-in `subagent` is separate. |
| `pi::sdk::{create_read_tool, create_bash_tool, create_edit_tool, create_write_tool, create_grep_tool, create_find_tool, create_ls_tool, create_hashline_edit_tool, create_all_tools}` | Stable | Default non-delegating tool constructors. |
| `pi::sdk::{tool_to_definition, all_tool_definitions}` | Stable | Default non-delegating tool schema helpers. |
| `pi::sdk::{SubscriptionId, EventListeners, EventSubscriber, OnStreamEvent, OnToolEnd, OnToolStart}` | Stable | Event subscription and hook types. |
| `pi::sdk::{SessionOptions, ToolFactory, ToolFactoryContext, ExplicitBuiltinTools, default_tool_registry}` | Stable | In-process session construction and custom tool registry extension points. |
| `pi::sdk::{AgentSessionHandle, AgentSessionState, create_agent_session}` | Stable | Primary in-process SDK entry point and state handle. |
| `pi::sdk::{SessionPromptResult, SessionTransport, SessionTransportEvent, SessionTransportState}` | Stable | Unified in-process/RPC transport adapter. |
| `pi::sdk::{RpcTransportClient, RpcTransportOptions}` | Stable | Subprocess RPC transport client. |
| `pi::sdk::{RpcBashResult, RpcCancelledResult, RpcCommandInfo, RpcCompactionResult, RpcCycleModelResult, RpcExportHtmlResult, RpcExtensionUiResponse, RpcForkMessage, RpcForkResult, RpcLastAssistantText, RpcModelInfo, RpcSessionState, RpcSessionStats, RpcThinkingLevelResult, RpcTokenStats}` | Stable | RPC request/response payloads. |
| `pi::sdk::{RpcForkContentResult, edit_fork_content}` | Stable | Native fork selection and attachment-preserving edits. `RpcForkContentResult` is non-exhaustive. |

`RpcTransportClient::fork_with_content` returns editable prose in
`RpcForkContentResult.text` and the full ordered native blocks in `content`
when the selected prompt was structured. Image, audio, and video bytes remain
attached to those blocks; no source file needs to exist when resubmitting.
After checking `cancelled`, pass
`content` to `prompt_with_content` or `stream_prompt_with_content`. The fork
itself does not submit the selected prompt. For plain text prompts, `content`
is `None`; older servers that omit the field also decode successfully. An
extension veto returns `cancelled: true`, empty `text`, and no content.

The existing `fork` method keeps its `RpcForkResult` text-only API, including
its original public fields and `PartialEq`/`Eq` implementations. Both methods
send the same RPC `fork` command. Use `fork_with_content` when attachments
must survive selection and resubmission.

To edit a structured selection, `pi::sdk::edit_fork_content` replaces the
prose while retaining its native attachments. Pass the returned blocks,
the original `text`, and the edited text. An unchanged edit preserves the
complete original block layout and text metadata.

## Migration Map (TypeScript -> Rust)

| TypeScript surface | Rust SDK surface |
| --- | --- |
| `createAgentSession(options)` | `pi::sdk::create_agent_session(SessionOptions)` |
| `session.prompt(text, onEvent)` | `AgentSessionHandle::prompt(text, on_event)` |
| `session.subscribe(listener)` | `AgentSessionHandle::subscribe(listener)` |
| `unsubscribe()` | `AgentSessionHandle::unsubscribe(subscription_id)` |
| `session.setModel(provider, model)` | `AgentSessionHandle::set_model(provider, model)` |
| `session.setThinkingLevel(level)` | `AgentSessionHandle::set_thinking_level(level)` |
| `session.compact()` | `AgentSessionHandle::compact(on_event)` |
| In-place context handoff | `AgentSessionHandle::handoff(focus, abort, on_event)` / `RpcTransportClient::handoff(focus)` |
| `session.abort()` | `AgentSessionHandle::new_abort_handle()` + `prompt_with_abort(...)` |
| `session.steer(...)`, `session.followUp(...)` | `RpcTransportClient::steer(...)`, `RpcTransportClient::follow_up(...)` |
| RPC bridge client | `RpcTransportClient` / `SessionTransport::RpcSubprocess` |

## Recipe 1: Create In-Process Session and Prompt

```rust
use futures::executor::block_on;
use pi::sdk::{AgentEvent, SessionOptions, create_agent_session};

fn main() -> pi::sdk::Result<()> {
    let mut session = block_on(create_agent_session(SessionOptions {
        provider: Some("openai".to_string()),
        model: Some("gpt-4o".to_string()),
        api_key: Some(std::env::var("OPENAI_API_KEY").unwrap_or_default()),
        no_session: true,
        ..SessionOptions::default()
    }))?;

    let message = block_on(session.prompt("Summarize src/sdk.rs", |event: AgentEvent| {
        eprintln!("{event:?}");
    }))?;

    println!("{message:#?}");
    Ok(())
}
```

### Native image, audio, and video prompts

Use `prompt_with_content` when the prompt contains ordered text and native
attachments. `ImageContent` carries images; `MediaContent` carries audio or
video with a MIME type and optional display name. The `data` field contains
base64 payload bytes, not a path or URL. Pi does not fetch input sources from
this method.

```rust
use pi::sdk::{AgentSessionHandle, ContentBlock, MediaContent, TextContent};

async fn summarize_clip(
    session: &mut AgentSessionHandle,
    clip_base64: String,
) -> pi::sdk::Result<()> {
    let response = session
        .prompt_with_content(
            vec![
                ContentBlock::Text(TextContent::new("Summarize this clip.")),
                ContentBlock::Media(MediaContent {
                    data: clip_base64,
                    mime_type: "video/mp4".to_string(),
                    name: Some("clip.mp4".to_string()),
                }),
            ],
            |_| {},
        )
        .await?;
    println!("{response:#?}");
    Ok(())
}
```

`prompt_with_content_with_abort` accepts an `AbortSignal` for the same input.
Both methods use the handle's normal persistence, retry, failover, and event
subscriptions. Recovery reuses the accepted user message, without appending
the media again or repeating input hooks. Media-only prompts are supported;
an empty block list or an assistant-only block is rejected before appending
the user message.

In-process turns can also recover once from a provider context-window overflow
when session compaction is enabled. The SDK removes the failed response, compacts
and saves the active context, then continues with the accepted input and completed
tool results. It only summarizes older history: the current request's native media
and all completed tool pairs remain intact even when they exceed the usual
keep-recent budget. With no safely older prefix, recovery stops. This maintenance
path remains enabled when transient retries are disabled. It emits
`auto_compaction_start` with reason `overflow` and a successful
`auto_compaction_end` with `willRetry: true`. Cancellation, failed persistence,
an ineffective summary, or a second overflow ends recovery without replaying tools.

`SessionTransport::prompt_with_content(content, on_event)` provides this input
over either backend. `RpcTransportClient::prompt_with_content(content)` and
`prompt_with_content_streaming(content, streaming_behavior, on_event)` send
the ordered RPC `content` array. The subprocess path validates before assigning
a request ID or writing input, including a 256-block limit, at most 32 audio/video
blocks, and a 64 MiB serialized content limit that counts JSON escaping and
metadata. The server also enforces its configured per-media limit (64 MiB by
default). RPC native text is literal; use the ordinary text API when you want
server-side template, extension-command, or magic-keyword processing.

For an explicit retry, `prepare_retry_content().await` returns the abandoned
turn as `UserContent::Text` or `UserContent::Blocks`. Submit it through `prompt`
or `prompt_with_content` respectively. The abandoned branch remains in the
session tree, and the parent leaf is persisted before the live context moves.
Failed persistence preserves the live branch and fences further provider calls
until recovery. The existing `prepare_retry()` accepts text-only stored input;
it refuses structured input before mutation and directs callers to the native API.

Input hooks retain their existing text/image interface. When a hook leaves
those fields unchanged, the complete original block order is preserved. When
it edits them, replacement text occupies the first original text position,
replacement images occupy image positions, and extra images append at the
end. Audio/video blocks remain in the prompt. Providers use their existing
native media transport where supported; unsupported media becomes a visible
omission placeholder. The local transcript retains the native content.

Gemini-family providers accept native audio/video. OpenAI Chat Completions
models that declare audio input and explicit audio pricing accept WAV/MP3 and
return text; the bundled `openai/gpt-audio-1.5` is configured for this path.
The same behavior applies to saved history and media returned by tools.
Text and audio charges contribute to the shared spend limit separately;
missing or ambiguous audio billing prevents further requests and remains
recorded across session restoration. See
[native audio model configuration](models.md#native-audio-with-openai-chat-completions)
for pricing and transport bounds.

Media names respect the configured secret-screening policy. A MIME type that
contains secret material is refused when screening is enabled because replacing
part of that identifier could change how the provider handles the attachment.
Encoded payload bytes remain opaque to the text secret detector.

### Manual compaction and ordered pauses

`AgentSessionHandle::compact(instructions, on_event).await` and
`shake(on_event).await` run explicitly, including when automatic compaction is
disabled. They return `false` when there is no useful older context to compact.
The cancellable variants are `compact_with_abort(instructions, signal, on_event)`
and `shake_with_abort(signal, on_event)`. Pass an `AbortSignal` derived from a
retained `AbortHandle`, then keep awaiting the operation after cancellation so
provider cleanup and any admitted durable save can finish. Manual lifecycle
events are paired on success, no-op, failure, and cancellation.

For subprocess sessions, `RpcTransportClient::compact_in_mode(mode, instructions)`
returns a typed `RpcCompactionResult`. Use `ManualCompactionMode::Summary` for
the normal keep-recent window, `Aggressive` to halve it for this request, or
`Shake` for local removal of bulky older tool output. Native shake processing
does not request a model summary or refresh credentials. All modes keep the
native extension hooks, privacy handling, source checks and durable installation
boundary. They do not change automatic compaction settings.

`compact_in_mode_with_events(mode, instructions, callback)` also forwards live
progress and extension UI frames. Existing `compact`, `compact_with_instructions`
and `compact_with_events` calls select `Summary`. Retain a cloned
`control_handle()` before starting the operation so another task can send
`abort()`; continue awaiting its terminal response after cancellation.
An unavailable cut or skipped pass returns the RPC error after paired progress
events, matching the existing subprocess compaction contract.

For an in-process controlled turn, its `SessionControlHandle` can insert one
`insert_yield_barrier()`. Input already admitted runs before the barrier; later
input remains in the mailbox. Await the controlled turn, check
`yield_barrier_can_run(id)`, and verify that the host still owns the same session
and branch before running maintenance. A ready barrier alone does not establish
successful persistence. `take_pending_at_barrier(id)` atomically claims the
operation and returns unclaimed input before and after it; a stale claim returns
`None`. Retain those native inputs for resumption or restoration on failure.

### In-place handoff

`AgentSessionHandle::handoff(focus, &abort_signal, on_event).await` generates a
continuation brief and replaces an older safe prefix in the current session.
It uses the native handoff transaction: configured privacy screening, extension
hooks, exact-source validation, and persistence before installation. Session ID,
path, and the latest complete authored turn remain intact, including native
image/media blocks and completed tool work. The configured keep-recent budget
still applies. Automatic compaction enablement, thresholds, and modes do not
disable or change this explicit operation.

The focus is literal text with a limit of 4096 UTF-8 bytes and no NUL. Empty
focus is valid. If there is no older safe prefix, synthesis fails, an extension
cancels, or the source changes during generation, the method returns an error.
It never installs an empty or local fallback summary. A failed save preserves
the live context and retains the native persistence fence.

Session subscribers and `on_event` receive `AutoCompactionStart` with reason
`handoff`, followed by `AutoCompactionEnd`. This operation has no user prompt
and emits no `AgentEnd`. On successful return, both the durable Session and the
handle's live Agent messages contain the installed projection.

Create an `AbortHandle`/`AbortSignal` pair before admitting the operation.
`abort_handle.signal()` can derive another signal later without losing an
earlier abort. Signal cancellation through the handle and keep polling the
handoff future until it returns; dropping a future cannot promise asynchronous
persistence cleanup.

For a subprocess, `RpcTransportClient::handoff(Some(focus)).await` returns a
`RpcCompactionResult`. `handoff(None)` uses empty focus, and
`handoff_with_events(focus, callback)` forwards live native lifecycle and
extension UI frames. A cloned `control_handle()` can send `abort` or extension
UI replies while the client is borrowed by the pending handoff. Keep awaiting
the terminal `handoff` response after cancellation. The server rejects a
handoff during another turn, maintenance operation, or foreground bash command.

`RpcSessionState::context_tokens` estimates the selected branch's active model
context, excluding archived and sibling history. `context_window` is the
resolved model capacity or `None` when unknown. Read these values at an idle
boundary for scheduling; they are estimates, not cumulative provider usage.
The fields default to zero/`None` when connecting to an older server.

### Checkpoints and branch rewinds

`mark_checkpoint(name, note).await` records the current conversation boundary.
`rewind_to_checkpoint(Some(name)).await` summarizes the active span after that
marker and replaces the span with its report. The original entries remain in
the session tree. The boundary is resolved from the current tree projection,
so a retained checkpoint still works after compaction changes message counts.
A checkpoint that compaction removed from the active context is refused;
restore its original branch or mark a new checkpoint.

`rewind_to_user_message(entry_id).await` moves to the parent of a selected user
message and returns its editor preparation. Sending the next prompt creates a
sibling branch. Both rewind methods save a private candidate before changing
the live conversation. Checkpoint creation uses the same persistence ordering.
An interrupted or failed save preserves the live view and blocks further
provider requests until persistence is recovered. Ephemeral sessions apply
the change in memory without writing a file.

Checkpoint summarization respects provider admission and the configured secret
policy. A summary error or privacy refusal leaves the span intact. If an
extension changes the session during summarization, the stale report is
rejected without overwriting that change.

### Tool selection and workspace trust

`SessionOptions::enabled_tools: None` resolves the default tools and persistent
optional-tool settings when each session is constructed. `Some(names)` is an
explicit selection with CLI precedence; `Some(Vec::new())` disables built-in
tools. Hosts rebuilding sessions should preserve `None` when the user omitted
a tool selection, including when settings happen to disable every default
tool. See [Optional tools](settings.md#optional-tools) for activation flags and
load modes.

To keep automatic built-ins within that resolved selection, install
`ExplicitBuiltinTools` through the existing factory hook:

```rust
use pi::sdk::{ExplicitBuiltinTools, SessionOptions};
use std::sync::Arc;

let options = SessionOptions {
    enabled_tools: Some(vec!["read".into(), "grep".into()]),
    tool_factory: Some(Arc::new(ExplicitBuiltinTools)),
    ..SessionOptions::default()
};
```

This excludes automatic browser, computer, media, memory, and `manage_skill`
tools unless the resolved list includes them. Backend prerequisites still
apply. A derived `xdev` dispatcher exposes only the admitted discoverable
tools, and an empty list retains the disabled-builtins policy. With
`enabled_tools: None`, configured optional-tool flags still contribute to
the resolved list. The ordinary default factory keeps its existing behavior.

`ExplicitBuiltinTools` receives the current session's workspace, effective
trust decision and guard, and undo recorder. These resources are resolved
again for each session construction, including replacement sessions. Existing
custom factories keep their `create_tool_registry` implementation and behavior;
they can override `create_tool_registry_with_context` to use the same
`ToolFactoryContext`. Extensions and MCP servers retain their separate loading
and authorization controls.

Programmatic callers keep the existing `workspace_trusted` contract when
`workspace_trust_guard` is `None`, its default. Hosts that reuse discovered
project extension paths or a launch package manager can capture the actual
`workspace_trust::establish` result with
`WorkspaceTrustGuard::from_established` and pass that guard in
`SessionOptions::workspace_trust_guard`. Its original trust decision takes
precedence over the boolean. The SDK verifies the requested workspace and
current trust before loading settings, credentials, tools, MCP, or extensions,
using the captured configuration roots.

The default registry passes that same admission to `subagent` discovery.
Project agent definitions are excluded when workspace trust is denied, while
bundled and global definitions remain available. A guard also revalidates
profile contents before delegation. Direct `SubagentTool` and `ToolRegistry`
constructors default to excluding project profiles; standalone hosts can use
`SubagentTool::with_project_trust` for an explicit decision, or
`with_workspace_trust_guard` to retain a checked launch admission.
Custom `ToolFactory` implementations own their registry policy and can pass
the admission from `ToolFactoryContext` through
`ToolRegistry::with_workspace_trust`, or use
`ToolRegistry::with_builtin_tool_policy` to control automatic additions too.
Merely receiving a `Config` does not grant project profile access.

The guard never replays an earlier `--trust` flag. A changed scoped project
surface or revoked grant produces `PI_WORKSPACE_TRUST_RESTART_REQUIRED`;
a fresh launch must re-establish trust and resolve its resources. A previously
denied launch cannot become trusted through a cloned options object.
Hosts that reload resources outside SDK construction must also validate the
guard before resolving packages or executing cached project paths. Both
terminal UIs validate before resource loading; the default UI also validates
before session replacement side effects.

### Durable file undo for SDK hosts

SDK hosts can opt into persisted file undo by supplying a
`FileMutationRecorder` through `SessionOptions::mutation_recorder`. The
ordinary recorder remains in memory. Durable journals currently require Unix;
non-Unix construction fails closed until native ownership and persistence
protections are qualified. Linux restart tests exercise the journal engine;
this does not establish macOS or full application lifecycle qualification.
Use a stable, host-owned identifier for
one conversation and the same canonical workspace roots when reopening its
journal:

```rust
use pi::sdk::SessionOptions;
use pi::undo::FileMutationRecorder;
use std::{io, path::PathBuf, sync::Arc};

fn options_with_durable_undo(
    session_id: &str,
    cwd: PathBuf,
) -> io::Result<SessionOptions> {
    let cwd = std::fs::canonicalize(cwd)?;
    let recorder = Arc::new(FileMutationRecorder::for_session(
        session_id,
        std::slice::from_ref(&cwd),
    )?);
    if let Some(error) = recorder.stats().durability_error {
        return Err(io::Error::other(error));
    }
    Ok(SessionOptions {
        working_directory: Some(cwd),
        mutation_recorder: Some(recorder),
        ..SessionOptions::default()
    })
}
```

`for_session` uses a private directory under the configured agent directory.
Hosts that own a separate private state directory can call `open_journal`
with an explicit path, session identifier, roots, and byte budget. Keep the
journal outside imported or shared source trees. Retain the same `Arc` when
rebuilding the same live session; a new session or fork needs a different
identifier and recorder. A journal holds its exclusive lease until the last
recorder reference is dropped.

The recorder's allowed root set is fixed for its lifetime. SDK workspace-root
changes do not retarget an existing recorder. Hosts must keep those roots fixed
while the recorder is attached; to change the set, rebuild with a new recorder
and identifier for the new canonical roots. Do not retain an old recorder as an
undo path after revoking a root. Reopening the old identifier with different roots
fails closed and preserves the original journal for inspection.

Custom mutators must check the result of `begin_file` before touching a file.
It returns an error when a durable pre-write intent cannot be saved or the
journal has lost authority. The built-in mutators propagate that error before
their write. Call `commit` after successful persistence, or `abort` after any
rollback has finished. A failure while saving the completed state leaves the
already-persisted pending intent available for conservative restart recovery.

The journal preserves the bounded content-addressed history, verifies saved
hashes and workspace scope, and refuses ambiguous recovery. An edit that was
pending when the process stopped becomes a gap that blocks replay through it;
old redo history is discarded. An interrupted restore requires manual
reconciliation. Corrupt, busy, replaced, or unsafe journals are preserved for
inspection. `for_session` returns a recorder with undo disabled in that case;
`open_journal` returns the error directly. Hosts should surface
`RecorderStats::durability_error` instead of claiming recovery succeeded.
Recorded mutators also refuse writes through an unavailable durable recorder;
opening a conversation does not silently downgrade its persistence contract.

External content changes still require explicit force. Force cannot override
missing snapshots, unsafe paths, pending mutations, or failed journal
authority. Multi-file restore is a sequence of atomic file replacements, so a
failure can leave a partially restored unit requiring inspection. Separate
session journals do not serialize all writers to the workspace.
An uncoordinated writer can still change an existing file between its final
content check and replacement; hosts must coordinate concurrent writers.
Automatic CLI and terminal-session restart wiring requires separate lifecycle
qualification.

### Stream rules

SDK sessions load global stream rules from the configured agent directory and
project rules when the effective workspace trust decision is true (the guard's
decision when supplied, otherwise `SessionOptions.workspace_trusted`). Ambient
rules are omitted when context-file loading is disabled. The shared agent enforces
the rules across provider streams, cancels a matching draft before its tools
execute, and records a bounded corrective retry in the transcript. The newest
active-branch correction per rule survives compaction.

Hosts constructing `Agent` directly can use `set_stream_rules` for an explicit
validated set, or `set_stream_rule_source` for refreshable project/global files.
See [Live stream rules](stream-rules.md) for limits, trust, and retry behavior.

## Recipe 2: Session-Level Subscribers and Typed Hooks

```rust
use futures::executor::block_on;
use pi::sdk::{SessionOptions, create_agent_session};
use std::sync::Arc;

fn main() -> pi::sdk::Result<()> {
    let options = SessionOptions {
        on_tool_start: Some(Arc::new(|tool, args| eprintln!("tool start: {tool} {args}"))),
        on_tool_end: Some(Arc::new(|tool, output, is_error| {
            eprintln!("tool end: {tool}, error={is_error}, output={output:?}");
        })),
        on_stream_event: Some(Arc::new(|ev| eprintln!("stream: {ev:?}"))),
        ..SessionOptions::default()
    };

    let mut session = block_on(create_agent_session(options))?;
    let sub_id = session.subscribe(|event| eprintln!("session event: {event:?}"));

    let _ = block_on(session.prompt("read Cargo.toml", |_| {}))?;
    let _removed = session.unsubscribe(sub_id);
    Ok(())
}
```

## Recipe 3: Prompt Cancellation

```rust
use futures::executor::block_on;
use pi::sdk::{AgentSessionHandle, SessionOptions, create_agent_session};

fn main() -> pi::sdk::Result<()> {
    let mut session = block_on(create_agent_session(SessionOptions::default()))?;

    let (abort_handle, abort_signal) = AgentSessionHandle::new_abort_handle();
    let fut = session.prompt_with_abort("long running prompt", abort_signal, |_| {});
    abort_handle.abort();
    let _ = block_on(fut);
    Ok(())
}
```

## Recipe 4: Model and Thinking Controls

```rust
use futures::executor::block_on;
use pi::sdk::{SessionOptions, ThinkingLevel, create_agent_session};

fn main() -> pi::sdk::Result<()> {
    let mut session = block_on(create_agent_session(SessionOptions::default()))?;
    block_on(session.set_model("openai", "gpt-4o"))?;
    block_on(session.set_thinking_level(ThinkingLevel::Low))?;

    let state = block_on(session.state())?;
    println!("provider={} model={}", state.provider, state.model_id);
    Ok(())
}
```

## Recipe 5: Load Extensions in SDK Sessions

```rust
use futures::executor::block_on;
use pi::sdk::{SessionOptions, create_agent_session};
use std::path::PathBuf;

fn main() -> pi::sdk::Result<()> {
    let session = block_on(create_agent_session(SessionOptions {
        extension_paths: vec![PathBuf::from("extensions/my_extension.js")],
        extension_policy: Some("safe".to_string()),
        repair_policy: Some("ask".to_string()),
        ..SessionOptions::default()
    }))?;

    if session.has_extensions() {
        eprintln!("extensions loaded");
    }
    Ok(())
}
```

## Recipe 5b: Handle Extension UI Prompts and Permission Scope

Without a UI handler, SDK sessions fail closed: extension UI requests error and
capability prompts resolve to deny. Attach a handler to answer them in-process.

```rust
use futures::executor::block_on;
use pi::sdk::{
    ExtensionUiHandler, ExtensionUiRequest, ExtensionUiResponse, SessionOptions,
    create_agent_session,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

struct AllowOnce;

#[async_trait::async_trait]
impl ExtensionUiHandler for AllowOnce {
    async fn request_ui(
        &self,
        request: ExtensionUiRequest,
    ) -> pi::sdk::Result<Option<ExtensionUiResponse>> {
        Ok(Some(ExtensionUiResponse {
            id: request.id,
            // Plain `Value::Bool(allow)` keeps default persistence; an object
            // controls it per decision ("persist": false = this session only).
            value: Some(json!({ "allow": true, "persist": false })),
            cancelled: false,
        }))
    }
}

fn main() -> pi::sdk::Result<()> {
    let _session = block_on(create_agent_session(SessionOptions {
        extension_paths: vec![PathBuf::from("extensions/my_extension.js")],
        extension_ui_handler: Some(Arc::new(AllowOnce)),
        // `false` scopes all prompt decisions to this session's memory instead
        // of `~/.pi/extension-permissions.json` (default `true` = CLI behavior).
        persist_extension_permissions: false,
        ..SessionOptions::default()
    }))?;
    Ok(())
}
```

## Recipe 5c: Override Compaction Settings Per Session

```rust
use futures::executor::block_on;
use pi::sdk::{AutoCompactionMethod, ResolvedCompactionSettings, SessionOptions, create_agent_session};

fn main() -> pi::sdk::Result<()> {
    let session = block_on(create_agent_session(SessionOptions {
        // Used verbatim; `None` keeps the config/model-derived defaults.
        compaction_settings: Some(ResolvedCompactionSettings {
            enabled: true,
            context_window_tokens: 200_000,
            reserve_tokens: 32_768,
            keep_recent_tokens: 40_000,
            threshold_tokens: Some(60_000),
            threshold_percent: Some(75.0),
            method_order: Some(vec![AutoCompactionMethod::Shake, AutoCompactionMethod::Soft]),
            ..Default::default()
        }),
        ..SessionOptions::default()
    }))?;
    eprintln!("resolved: {:?}", session.compaction_settings());
    Ok(())
}
```

`threshold_tokens` and `threshold_percent` are optional earlier automatic
triggers; both default to `None` and either can be supplied alone.
`ResolvedCompactionSettings::trigger_tokens()` returns the smallest of the
context window minus reserved response tokens (with a minimum of zero), the
explicit token threshold, and the percentage of the context window rounded
down. The example becomes eligible at `60_000` tokens: the minimum of
`167_232` reserved-window tokens, `60_000` explicit tokens, and `150_000`
percentage-based tokens.

Eligibility starts at equality. The calculation uses `context_window_tokens`
each time; configuration-derived settings use the active model's window when
models change. An explicit `SessionOptions::compaction_settings` override
supplies its own capacity and budgets. Leave it as `None` to use the shared
[compaction settings](settings.md#compaction-defaults).

Token thresholds must be positive and percentage thresholds must be finite,
greater than zero, and at most `100`. Configuration files reject invalid
values; direct Rust settings ignore invalid optional thresholds defensively.
The keep-recent budget and safe-cut rules remain in force, so a threshold
cannot force an unsafe cut. Explicit `compact` and `shake` operations bypass
the automatic thresholds and enable switch.

`method_order` is an optional ordered list of `AutoCompactionMethod` values.
The example tries a provider-free shake before requesting a soft summary.
Each candidate must reclaim space and fit below the trigger with the actual
retained tail included. Only one successful candidate is installed. Ordinary
provider failures and insufficient candidates may advance; cancellation,
privacy, authentication, persistence, and cost failures remain terminal.
`Remote` is an unavailable choice until native remote-window replay exists;
it can precede a supported fallback but never issues a remote request.

Leave the list as `None` to keep the legacy automatic mode. Explicit lists
must be nonempty and contain no duplicate methods. Text and SnapCompact
rendering are supported; archive acceptance uses the effective image policy
and the same source-text allowance as the next provider request. Native
preparation includes the projected retained turns and preserved rule reminders,
and installation rechecks the complete candidate before saving it.

Low-level `compact_auto` calls also take an explicit `CompactionReader` with
`accepts_images` and `source_text_budget`; a manually constructed
`CompactionPreparation` must supply `retained_tokens` for the context that
will actually remain after session replay. Session-owned SDK operations bind
these values automatically. See the
[ordered-method settings](settings.md#ordered-automatic-methods) for details.

## Recipe 6: Use RPC Transport Client

```rust
use futures::executor::block_on;
use pi::sdk::{RpcTransportClient, RpcTransportOptions};

fn main() -> pi::sdk::Result<()> {
    let mut rpc = RpcTransportClient::connect(RpcTransportOptions::default())?;

    let state = block_on(rpc.get_state())?;
    println!("rpc session id: {}", state.session_id);

    let events = block_on(rpc.prompt("Hello from RPC"))?;
    println!("received {} rpc events", events.len());

    rpc.shutdown()?;
    Ok(())
}
```

### Interactive RPC session transitions

Session lifecycle hooks can ask the host to confirm a change or answer an
Ask card. Use the event-forwarding methods when those hooks are installed:

| Operation | Method | Result |
|---|---|---|
| Create a session | `new_session_with_events(parent, on_event)` | Cancellation state |
| Switch sessions | `switch_session_with_events(path, on_event)` | Cancellation state |
| Fork editable text | `fork_with_events(entry_id, on_event)` | Selected text and cancellation state |
| Fork native input | `fork_with_content_and_events(entry_id, on_event)` | Selected text, ordered attachments, and cancellation state |

Clone `rpc.control_handle()` before starting the operation. The callback or a
separate UI thread can use that handle's `extension_ui_response()` and
`ask_response()` while the operation owns the response reader. Echo the exact
UI request ID, plus `requestGeneration` for extension UI replies; choose
answers through the host's UI.
`AskAnswer` and `AskResponse` are exported through `pi::sdk`. Control reply
acknowledgements are kept separate from the operation's terminal response.

A hook veto returns `cancelled: true`. A before-hook error fails the operation.
If an after-hook fails after the session change commits, the callback receives
`session_transition_hook_error` with `phase: "after"` and `committed: true`,
followed by the successful operation result. That event does not mean the
session change rolled back. Forked input remains unsent, including when a
post-transition diagnostic is delivered.

Existing convenience methods keep their signatures and discard intermediate
events; use the methods above when the host needs to answer hook dialogs.

### Durable plan review over RPC

`RpcTransportClient` uses the same guarded plan lifecycle as in-process sessions.
Enter planning with `set_plan_mode(true)`, let the model submit its proposal,
then call `get_plan()` and `pending_review()` to capture an immutable
`RpcPlanReview`. Present its complete `text()` and keep that same value while
the user decides. Pass it to `approve_plan_review()` or `reject_plan_review()`;
a newer submission, session replacement, or checkpoint restoration makes an
older review stale, even when its text is identical.

```rust
let state = rpc.get_plan().await?;
if let Some(review) = state.pending_review()? {
    // Present review.text() and retain review until the user makes a decision.
    // After an explicit approval:
    let change = rpc.approve_plan_review(&review).await?;
    match &change.persistence {
        pi::sdk::RpcPlanPersistence::Saved => { /* saved successfully */ }
        pi::sdk::RpcPlanPersistence::MemoryOnly => { /* saving is disabled */ }
        pi::sdk::RpcPlanPersistence::Unchanged => { /* no transition needed */ }
        pi::sdk::RpcPlanPersistence::Unconfirmed { reason } => {
            eprintln!("Plan changed, but saving was not confirmed: {reason}");
            // Retry rpc.checkpoint_plan(), not the already-applied approval.
        }
    }
}
```

`RpcPlanChange.changed` describes the live decision; `persistence` describes
its independent save outcome. An unconfirmed save is returned as a successful
live transition, so repeating an old approval is not a recovery strategy.
`checkpoint_plan()` retries persistence without repeating the decision.
`state_error` reports when the post-transition snapshot was unavailable; it
also does not roll back the committed decision.

After reopening or selecting a saved session, `restore_plan_checkpoint()`
restores the selected branch's saved state, provided no live proposal or owned
prompt pin is present. Saved pending and approved proposals require **fresh
review**; off and planning checkpoints retain their respective modes. A saved
approval does not authorize execution in the new connection.
`set_plan_mode(false)` exits planning and removes only the owned approved-plan
context. These operations require an idle session and do not start a provider
turn.

## Recipe 7: Unified Transport Adapter (In-Process or RPC)

```rust
use futures::executor::block_on;
use pi::sdk::{SessionOptions, SessionTransport};

fn main() -> pi::sdk::Result<()> {
    let mut transport = block_on(SessionTransport::in_process(SessionOptions::default()))?;

    let _result = block_on(transport.prompt("Status?", |_event| {}))?;
    let _state = block_on(transport.state())?;
    block_on(transport.shutdown())?;
    Ok(())
}
```

`SessionTransport::shutdown()` is asynchronous for both backends. Await it to
flush pending in-process session writes and stop that session's background jobs,
hub services, extensions, and MCP transports. Subprocess transports close stdin so
Pi can finish accepted work, save pending session state, and stop its services.
The SDK continues draining stdout and waits up to 30 seconds for a successful
process exit. A nonzero exit or expired grace period returns an error. The SDK
then stops remaining owned descendants and joins its pipe workers. If it cannot
confirm process and pipe cleanup within another five seconds, it returns an error
and keeps a background worker responsible for the outstanding cleanup.

Once shutdown starts, the adapter becomes `SessionTransport::Closed`; prompt,
state, and model methods reject further use, and `as_in_process_mut()` /
`as_rpc_mut()` return `None`. Calling shutdown again returns the retained result
without repeating cleanup. Keep polling the first shutdown future: dropping it
leaves the adapter closed and records that completion is unconfirmed, so a later
shutdown cannot silently turn an interrupted cleanup into success. Direct
subprocess clients can select their grace period with
`client.shutdown_gracefully(timeout).await`, which consumes the client.
`RpcTransportClient::shutdown()` remains the synchronous immediate-stop method.

## Native Project Memory Synchronization

`AgentSessionHandle::sync_memory()` extracts reusable facts from the current
completed, persisted branch using its live provider and request options. Enable
`memory.backend` (`local` or `cass`) in the configuration and create the SDK
session with `no_session: false`. The operation works whether or not automatic
extraction is enabled:

```rust,ignore
let report = handle.sync_memory().await?;
println!("{}", report.summary());
```

The returned `MemorySyncReport` contains `status`, `retained`, `superseded`,
`duplicates` and `source_messages`; it does not echo extracted source text.
`updated` means an atomic extraction checkpoint was committed, including when
there were no durable facts to retain. `unchanged` means the same completed
source was already processed. `busy` means another extraction currently holds
the project's lease and the caller can retry. Automatic hooks can additionally
return `cadence` or `ineligible` without making a provider request.

For direct native construction, install settings with
`AgentSession::with_memory_settings(config.memory.as_ref())` or
`set_memory_settings`. The normal CLI, SDK and ACP builders already apply this
configuration. The native `AgentSession::sync_memory()` method exposes the same
explicit operation. Configure `memory.autoExtract: true` to extract after
completed saved turns and `memory.extractEveryTurns` to set the authored-turn
cadence (default 3, clamped to 1–100). Advisor and extension-generated user rows
do not advance the cadence. Automatic extraction is disabled by default and
does not run for ephemeral or delegated child sessions.

The operation is inline and tool-free, uses a 30-second abort-aware deadline,
and never changes the current model or starts a conversation turn. Automatic
calls also observe the native turn's remaining time budget; optional failures
do not fail a completed answer. The source is revalidated before committing
against the current session identity, branch content and attached workdir.
Processed-source checkpoints survive reopening and branch navigation. Project
leases prevent simultaneous extraction requests; expired leases can be retried.

Privacy discovery covers the complete bounded branch text and active memory
bank before a recent window is selected. The traversal admits at most 512 KiB
of branch text, 512 KiB of active memory evidence and 256 active memories; larger
inputs are refused. Requests include at most 48 recent text messages and 16
existing facts, with a combined source window of 128 KiB before JSON overhead.
Image, audio, hidden thinking and executable tool arguments are not sent as
learning evidence. The model may return at most eight 2 KiB facts. All facts,
FTS updates, audit events and the successful checkpoint share one transaction.
Only supplied generated facts whose original content, kind, tags and timestamp
still match can be superseded. Manual facts and later human edits are preserved;
replaced generated versions remain in the audited history.

## Compatibility Notes for Migrating Integrators

- `SessionOptions::default().no_session` is `true` (ephemeral by default).
- `SessionOptions::model_scope` accepts the ordered patterns and optional `:thinking` suffixes used by `--models`. Explicit provider/model and thinking choices take precedence; reopening retains the saved model when no explicit provider/model is supplied. With no scope override, the session uses its workspace's model scope before global enabled models.
- `SessionOptions::max_time` sets the wall-clock run limit (`None` by default). The agent checks it at turn boundaries, allows admitted tools to finish, and saves its time-cap marker with the conversation. Provider retries, fallback model switches, and context-overflow recovery retain the original clock and tool-iteration allowance even when prewalk is off. Time spent in failed requests and retry delays counts toward the same cap; recovery does not replay completed tools or replenish their allowance. A new public prompt or continuation starts a fresh run. The default TUI forwards `--max-time` to this option. This is a turn-boundary limit, not a hard interruption of an already admitted request or tool.
- `SessionOptions::out_enabled` explicitly overrides the `out.enabled` setting for interim Markdown replies. `out_default_enabled` supplies a host default only when neither the caller nor freshly loaded settings specify a value; it defaults to false. Interactive hosts set that default to true while preserving an explicit false after a workspace reload. See [interim replies](tools/interim-responses.md) for delivery and replay.
- In-process `AgentSessionHandle` exposes controlled prompt futures with a `SessionControlHandle` for steering, follow-up input, cancellation, and ordered yield barriers. `RpcTransportClient` exposes its own subprocess queue controls.
- `SessionTransport::prompt` returns `SessionPromptResult`, which is `InProcess(Box<AssistantMessage>)` or `RpcEvents(Vec<Value>)` depending on backend.
- Extension loading is opt-in via `extension_paths`, with `extension_policy`/`repair_policy` controls.
- Extension UI/capability prompts are answered via `SessionOptions::extension_ui_handler`; without one they fail closed (deny).
- Prompt decisions persist to disk by default (CLI parity); `persist_extension_permissions: false` or a per-response `"persist": false` scopes them to the session.
- `SessionOptions::compaction_settings` overrides the config/model-derived compaction settings verbatim when `Some`.

## Verified Reference Surfaces

- `src/sdk.rs`
- `tests/sdk_api.rs`
- `tests/sdk_unit.rs`
- `tests/sdk_integration.rs`


### RPC subprocess streaming

`RpcTransportClient::prompt_with_options_streaming` delivers each raw RPC event
as it is read instead of buffering the complete turn first. `SessionTransport::prompt`
uses that path, so its callback has the same live-delivery contract in subprocess
mode as in-process mode.

A server event that races ahead of the matching prompt acknowledgement is retained
under explicit count and byte bounds, then delivered in order after a successful
acknowledgement. A failed acknowledgement does not expose those speculative events.
Prompt acknowledgements must match both request id and command. Individual
line-delimited JSON frames are capped at 128 MiB; the pre-acknowledgement buffer
is bounded to 256 events and 256 MiB, including room for native user-message
echoes. Oversized or truncated frames fail
the transport rather than allocating without bound. Public generic RPC requests
cannot override the SDK-generated `type` or `id` fields.

The returned `RpcEvents` vector still contains the delivered events for callers
that need the completed transcript. Live callbacks are therefore additive, not a
change to the completion payload.

For a long turn whose events you render or forward as they arrive, use
`RpcTransportClient::stream_prompt(message, images, streaming_behavior, on_event)`
or `stream_prompt_with_content(content, streaming_behavior, on_event)`. These
methods return `Result<()>` and transfer each event to the callback without
retaining a transcript. Their client memory use does not grow with the number of
delivered events: the same bounded pipe queue and pre-acknowledgement buffer
apply. Any events retained by your callback are your application's responsibility.
The existing `prompt_with_options_streaming` and `prompt_with_content_streaming`
methods continue collecting and returning all events.

```rust
async fn stream(rpc: &mut pi::sdk::RpcTransportClient) -> pi::sdk::Result<()> {
    rpc.stream_prompt("Review the current changes", None, None, |event| {
        println!("{event}");
    })
    .await
}
```

Both callback-only methods use the same acknowledgement and cancellation rules
as the collecting methods. A failed acknowledgement delivers no speculative
events. Success means the callback received `agent_end`; inspect its `error`
field to distinguish a completed turn from a provider failure or abort.
Protocol and I/O failures return an error. Keep polling after sending
`control_handle().abort()` to preserve the connection for later requests;
dropping the stream future closes the transport.

### Cancellation and subprocess ownership

The ordinary `RpcTransportClient` request and prompt methods await pipe I/O
without blocking the caller's executor. A slow reader, a partial JSON response,
or a quiet provider stream leaves other futures on the same executor able to run.
Each connection owns a stdin worker and a stdout worker. The stdin queue holds
one pending frame; the stdout pump retains at most one queued frame and one
additional frame it is preparing or delivering. Each inbound or outbound JSON
frame can contain up to 128 MiB before its newline. This includes JSON escaping,
request IDs, and command metadata. An oversized command returns a local validation
error before dispatch, so the same connection and control handles remain usable.
The collecting methods also retain delivered events for their return value.

Dropping an in-flight request or prompt future closes the entire connection,
revokes retained control handles, and starts owned process-tree cleanup. This is
also the response to malformed acknowledgements, duplicate prompt acknowledgements,
truncated frames, or transport failure. Reconnect before making another request;
an interrupted exchange cannot safely donate its delayed response or terminal
events to the next operation. The SDK does not replay interrupted operations,
whose tool effects may already have happened. A well-formed server refusal
completes that request and leaves the connection usable. For a rejected command
or prompt acknowledgement, `Error::is_session_persistence()` identifies an
indeterminate save. Reconcile the session before starting another turn.
A structured budget refusal returns `Error::CostCap { spent, cap }`.

To abort a turn while keeping its session and connection, keep polling the prompt
future and send `RpcControlHandle::abort()` instead. Continue consuming through
its terminal `agent_end`; the control method confirms dispatch, while the prompt
stream reports the completed turn.

For a pending Bash request, send `RpcControlHandle::abort_bash()` and keep polling
`bash()` or `bash_with_events()` through its terminal Bash response. The returned
`RpcBashResult` reports cancellation, exit status, retained output, and any capture
limitations. This allows the same client to handle subsequent requests after the
command has settled. Dropping the Bash future invokes connection cleanup just as
dropping any other in-flight request does.

`shutdown()` and client destruction stop the owned subprocess and join its pipe
workers and reaper, including a reap started by earlier future cancellation.
Unix subprocesses get a private process group; Windows subprocesses enter the
existing Job discipline before running. Unix pipe workers also observe connection
closure while polling, so an inherited descriptor held outside the owned process
group does not keep a worker blocked on pipe EOF. If operating-system termination
fails, explicit shutdown reports the error and retains cleanup ownership for a
retry instead of waiting on pipe workers that may still be blocked.


### Control during RPC operations

Call `RpcTransportClient::control_handle()` before starting a subprocess prompt,
Bash command, compaction, or handoff when another thread, event loop, or live
callback may need to control it or answer a host UI request. The cloned
`RpcControlHandle` shares the serialized stdin writer, request-id allocator, and
connection lifetime. The pending operation remains the **only consumer of parsed
response frames**, so concurrent control never races a second consumer over the
RPC event stream.

| Host action | Control-handle method |
| --- | --- |
| Steer or queue a follow-up during a prompt | `steer(message)`, `follow_up(message)` |
| Send images, audio, video, or interleaved text during a prompt | `steer_with_content(content)`, `follow_up_with_content(content)` |
| Abort a prompt, compaction, or handoff | `abort()` |
| Cancel the pending Bash command | `abort_bash()` |
| Reply to an extension UI request | `extension_ui_response(request_id, request_generation, response)` |
| Answer or dismiss a question card | `ask_response(request_id, response)` |

These methods synchronously write a complete command to the pipe and return its
SDK-owned request id. They can wait on pipe backpressure; the async request and
prompt methods use the I/O workers described above. A successful control return means
the command was dispatched to the subprocess pipe; it does not claim the RPC
server accepted or completed the operation. Its acknowledgement is consumed by
the pending operation's single reader and is not forwarded to its event callback.
An expired UI reply can receive `resolved: false`, and a mismatched generation
can receive an RPC error, even though control dispatch succeeded. Use the ordinary
`RpcTransportClient` methods when you need an acknowledgement and no pending
operation currently owns the read lane.

The native content methods take `Vec<ContentBlock>` and preserve block order,
attachment payloads, and text whitespace. They send the RPC `content` field, so
text such as `/model ...` remains user content rather than a slash command or
template. They share `prompt_with_content` validation: assistant-only blocks,
malformed base64 or MIME types, excessive block counts, and content exceeding
the transport budget are rejected before allocating an ID or writing a frame.
The server still applies its own configured media and queue limits.
`RpcTransportClient::steer_with_content(content).await` and
`follow_up_with_content(content).await` provide acknowledged admission when the
client's response reader is idle; admission does not mean the queued input has
already reached the provider or been saved.

The control lane and ordinary requests use one atomic id sequence and one mutexed
writer, preventing duplicate IDs or interleaved JSON lines. Holding a control
handle does not keep the child process alive after the owning client shuts down
or an in-flight exchange is dropped; subsequent writes then fail.

### Bash commands with live hook UI

`RpcTransportClient::bash_with_events(command, on_event)` forwards non-response
frames while awaiting the terminal Bash result. This lets hosts display and
answer `extension_ui_request` and `ask_request` events raised by `user_bash`
hooks. Clone a control handle before starting the command and retain it in your
UI event loop, or use it directly from the callback. The existing `bash(command)`
convenience method discards these events; use the event-capable method when hooks
may need host input.

For extension replies, echo the event's exact `id` and `requestGeneration` through
`control.extension_ui_response(...)`. For question cards, pass the event's `id`
and the user's explicit answers or dismissal to `control.ask_response(...)`.
The ID returned by either control method belongs to the dispatched response
command and is separate from the UI request ID. A reused UI request ID still
requires the generation from the particular event the user answered.

Keep polling the Bash future while the UI is active and after sending a reply or
abort. Only the terminal Bash response completes the request; UI acknowledgements
and unrelated lifecycle events do not. The live callback does not promise output
chunks from the shell process. Captured output arrives in `RpcBashResult`, whose
optional `capture` metadata distinguishes complete capture from partial output,
artifact truncation, and artifact failures.
