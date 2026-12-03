# Changelog

All notable changes to **pi_agent_rust** are documented here.

Versions marked **Release** have published binaries on
[GitHub Releases](https://github.com/Dicklesworthstone/pi_agent_rust/releases).
Versions marked **Tag-only** exist as git tags without a corresponding GitHub
Release (no downloadable binaries). Versions marked **Draft** have an
unpublished draft release on GitHub.

Repository: <https://github.com/Dicklesworthstone/pi_agent_rust>

---

## [Unreleased]

### Added

- **Authenticated terminal session restoration (OSC 7577).**
  Classic TUI and FrankenTUI advertise the exact saved session and working directory after an accepted save, including during the first active turn. Resume commands preserve reviewed launch restrictions and the current approval mode, omit prompts and credentials, and decline unsupported launch authority. Explicit quit and committed session replacement retire old records; terminal loss retains them, and foreground reacquisition issues a fresh authenticated report.
- **Morse inference provider and public model discovery (`#291`).**
  Added the `morse` OpenAI-compatible provider preset (`MORSE_API_KEY`, `https://inference.trymorse.ai/v1`), restricted `/v1/models` discovery for Morse to executable `chat` models, parsed Morse top-level `reasoning_efforts`, and forwarded plain `reasoning_effort` on Chat Completions requests for reasoning-capable models.
- **Complete JSON provider endpoints, OpenRouter tool-turn reasoning, and Copilot routing.**
  Added support for non-streaming / complete JSON Chat Completions and Responses endpoints (including Azure non-streaming deployments), preserved OpenRouter reasoning through tool turns, routed GitHub Copilot models through their catalog-declared Responses or Chat API with conversation-derived vision/turn attribution headers, and preserved cumulative provider snapshots end to end across ACP and terminal clients.
- **TUI prompt keyboard navigation, mobile focus handling, and concurrent prompt queueing (`#289`).**
  Added keyboard navigation across extension dialogs in classic TUI and FrankenTUI, modal Enter submission independent of editor keymaps, Enter-target choice highlighting in multiline prompts, mobile prompt key handling and focus restoration, non-consuming `ask` reply validation, and concurrent prompt queueing without dropping approvals.
- **ACP native plan review, code mode, clarification editor forms, and context maintenance.**
  Added native ACP plan review and code-mode workflows, clarification prompts via editor forms, native context maintenance commands, and workspace-confined no-follow file I/O with bounded editor input.
- **Extension Web Streams pipelines, bounded filesystem/chokidar watching, and Fetch multipart bodies.**
  Implemented Web Streams `pipeTo`/`pipeThrough`/`TransformStream` pipelines, `AbortSignal` stream pipelines, sync/async iterable streaming on consumer demand, bounded recursive `chokidar` watching, real filesystem metadata (`stat`/`lstat`/`fstat`) with bounded `watchFile` polling, deferred file-descriptor callbacks, and bounded Fetch file/multipart bodies.
- **Persistent `defaultTools` setting across session hosts.**
  `tools.defaultTools` persists default built-in tool selection across CLI, TUI, RPC, and SDK hosts.
- **Bounded `tool.batch`, grouped/keyed workpools, and pre-first-commit subagent worktrees.**
  Exposed bounded native `tool.batch` with mutation barriers in Python and JavaScript `eval` cells, added keyed batches and streaming grouped item yields for reusable subagent workpools, inherited revocable workspace roots across native delegation, isolated subagent worktrees in repositories before the first commit, and streamed all native subagent tasks through bounded private stdin.
- **Python `eval` JPEG, GIF, and WebP image returns.**
  Python `eval` cells now return JPEG, GIF, and WebP images alongside PNG.
- **Durable RPC plan review and FrankenTUI manual compaction modes.**
  Added exact-proposal RPC plan review approval and honored manual compaction mode selection through queued recovery in FrankenTUI.
- **Dedicated `pi_agent_rust_soak` DSR lane and Linux-hosted Windows cross-compile check.**
  Added the opt-in session-duration and sustained tool-concurrency soak lane (`pi_agent_rust_soak`, GH #213) and a 12th DSR quality check verifying `x86_64-pc-windows-gnu` compilation on Linux workers.
- **Paginated native Anthropic and Google Gemini model discovery.**
  `--fetch-models` now paginates native Anthropic `/v1/models` and Google Gemini `/models` catalogs with cursor-loop detection, explicit credential/header precedence, and last-complete-catalog preservation on failure.
- **Background `eval` cell execution.**
  Python and JavaScript `eval` cells can run as owned native background jobs with immediate job acknowledgments, incremental progress, revocable tool hosts, admission/live privacy composition, cancellation, and absolute admission-to-completion deadlines.
- **Incremental Node/Web compression streams, mixed Web/Node pipelines, and owned `FileHandle` streams.**
  Added native `gzip`/`deflate`/`deflate-raw` codecs for `node:zlib` and global `CompressionStream`/`DecompressionStream`, direct `ReadableStream`/`WritableStream`/`TransformStream` stages in `node:stream` `pipeline()`, owned `FileHandle` streams in `node:fs`, and bounded readable subprocess output with exit-triggered flushing.
- **RPC aggressive and provider-free `shake` compaction.**
  RPC `compact` accepts `mode: "summary" | "aggressive" | "shake"`, paired with typed `RpcTransportClient::compact_in_mode` and `compact_in_mode_with_events` SDK methods.
- **Interactive OSC 7501 terminal status reporting.**
  Classic TUI and FrankenTUI emit fixed-vocabulary OSC 7501 terminal state reports (`idle`, `working`, `blocked:kind=permission|question|auth`, `done`, `error`) without leaking prompts, paths, or credentials.
- **Owned ACP planning model roles and launch plan mode.**
  ACP editor sessions honor launch plan mode and exact autoapproval, apply owned planning model roles with restoration, preserve explicit user model intent during automatic role transitions, and retire role ownership on branch navigation.

### Changed

- **Startup and idle-memory deferral.**
  Deferred extension model JSON serialization, TLS client initialization, and the interactive-only `/btw` HTTP client off the non-interactive startup path.
- **Package-qualified extension IDs (`npm:` and `package:`, `#288`).**
  Extensions declared in `pi.extensions` now receive `npm:<package>:<filename>` (when installed under matching `node_modules`) or `package:<package>:<filename>` (for local/Git packages) IDs so unrelated packages declaring `./src/index.ts` load side by side while preserving legacy denies and lower quotas.
- **Hostcall dispatch and superinstruction fast paths.**
  Activated Tier-2 trace-JIT compilation on live support counts, eliminated redundant superinstruction recompilations with exact snapshot guards and a unified FNV-1a motif table, wired the calibrated e-graph cost model, and skipped reactor mesh overhead when no mesh is active.
- **208/208 (100%) must-pass extension conformance.**
  Scoped bundled monorepo manifest scanning (`tests/ext_conformance/VALIDATED_MANIFEST.json`) and aligned `scripts/report_swarm_claim_readiness.py` so retired historical drop-in verdicts no longer mask live extension/full-suite status.
- **Workspace MSRV raised to Rust 1.97** alongside updated `fsqlite` and `asupersync` floors.

### Fixed

- **Recovered plan ownership follows classic TUI and RPC navigation.**
  Startup, session replacement, branch navigation, and forks restore checkpoint-only planning restrictions and bind durable submission to the accepted session. Copied fork checkpoints receive the new session identity before saving; invalid targets preserve current approval and files. Recovered proposals require fresh review, disabled built-ins stay off, and goal/ACP replay keeps unreadable histories read-only.
- **File stream cancellation prevents unintended transfers.**
  `fs.createReadStream`, `fs.createWriteStream`, and `FileHandle` streams honor constructor `AbortSignal` options. Already cancelled pathname streams cannot create or truncate files; active cancellation settles queued writes and stops reads while preserving descriptor ownership and cleanup policy.
- **Recovered planning sessions can submit durable proposals.**
  SDK startup restores the session-owned `submit_plan` tool after extension loading, so a reopened read-only session can finish planning through fresh review. Shared branch/retry installation validates checkpoint-only restrictions before saving and installs the recovered gate and tool only after persistence succeeds, preserving current approval on invalid targets or failed saves.
- **Saved planning restrictions survive session startup.**
  CLI and SDK session startup restore the selected branch's saved planning restrictions, including checkpoint-only records. Previous approvals reopen in read-only planning and require a fresh review; malformed current checkpoints stop startup. Restoration preserves explicit disabled-tool policy and does not replay old prompts, model-role ownership, or provider turns.
- **Private terminal restore credentials stay out of tools and extensions.**
  Strip `OSC7577_TOKEN` at standard and PTY process admission, including explicit environment overrides, and from package, credential, Git/SSH, and other helper processes. Extension environment snapshots and secret-broker overrides cannot disclose it or broaden a caller-supplied snapshot after filtering.
- **Extension stream cancellation owns queued work and adapter cleanup.**
  `Readable`, `Writable`, `Duplex`, `Transform`, and `PassThrough` now honor constructor `AbortSignal` options, refuse work after cancellation, and retain asynchronous iterator/Web-stream cleanup until it finishes. Completion retires signal listeners, and failed Web adapter acquisition cannot cancel another reader or writer.
- **Encoded extension stream producers preserve binary data.**
  `Readable.push(chunk, encoding)` now decodes producer hex/base64/other string encodings before buffering, accounts for the decoded byte length, honors `defaultEncoding`, and feeds split characters through the consumer's stateful decoder. Invalid string encodings fail before changing queued data; object-mode values remain intact.
- **Shared TypeScript Pi settings warnings (`#287`).**
  Stopped reporting settings belonging to Pi's TypeScript implementation (`cacheWarming`, `defaultProjectTrust`, `enableInstallTelemetry`, `extensionChangelogVersions`, `showCacheMissNotices`, `terminal.showTerminalProgress`, `warnings`, etc.) as unrecognised settings while still warning on typos.
- **Node/Web stream backpressure, decoding, corking, and file-stream lifecycle.**
  Honored `Readable` producer demand and `Transform` backpressure, made HTTP `IncomingMessage` response bodies demand-driven readable streams, preserved multi-chunk UTF-8/UTF-16/base64 text via per-readable `StringDecoder`, delivered vectored writes and writable corking, preserved whole `Buffer`/string sources while rejecting null iterable chunks, propagated cloned `tee()` failures and cancellation ownership, bound `createReadStream` byte ranges and open descriptors, and accepted JS `undefined` in host `readdirSync`/`readFileSync` bridges.
- **Session history recovery, branch-scoped plan revocation, and compaction safety.**
  Resumed full session histories with alternate-copy recovery, replayed native retry content after durable classic-session rewinds, retired branch-scoped plan approval across classic TUI, FrankenTUI, SDK, and RPC navigation/retry, honored cancellation before compaction provider work and durable installation, kept context-excluded shell commands out of summary inputs, preserved retained turns across repeated overflow recovery, and propagated `session_dir` across RPC `switch_session`.
- **Provider selection, model scoping, and malformed JSON/SSE guards.**
  Preserved registered namespaced model IDs and extension provider ownership across CLI, ACP, scope, and roles, committed model and reasoning selections atomically, persisted auth recovery before resuming interactive input, retained incomplete SSE lines across transport fragments, suppressed ambiguous OpenAI tool-argument streaming previews, and rejected ambiguous Bedrock tool/billing JSON and interrupted Responses streams before tool completion.
- **Cancellation, admission, durability, LSP/MCP, and OS process-race hardening.**
  Fenced native agent reuse after abandoned tool effects, retired native subagent children with their live parent/SDK scopes, repaired subagent schema output without replaying task effects, revalidated parallel tool-batch effects (`TOOL_BATCH_EFFECTS_CHANGED`), made native job/subagent/worker/pool/model-job admission asynchronous and owned, streamed large-file `grep` context, refreshed LSP peer documents and rejected stale diagnostic reports, recovered MCP notification streams after session renewal, explicitly unlocked job `flock(2)` descriptors before close, retried transient Unix `ETXTBSY` spawns under `OPENPTY_CLOEXEC_GATE`, and accepted RCH 2.1.37 `tree=<oid>` clean-overlay receipts in `scripts/perf/orchestrate.sh` and perf gates.
- **Extension isolation, MCP SSE recovery, and interactive fixes.**
  Isolated extension model catalogs and timer controls across activation lifetimes, preserved the first session-operation veto, supported atomic virtual directory renames, honored runtime `HOME`/`USERPROFILE` in `node:os` `homedir()`, retired expired TUI extension dialogs, kept interactive RPC session hooks responsive to control replies, and hardened MCP SSE reconnection and framing checks.
- **SQLite history preservation, discovery validation, compaction bounds, and pipe-race fixes.**
  Preserved original SQLite history during checkpoints and legacy media migration, recovered SQLite session listings without loading attachments, validated session identity and workspace when resuming from discovery, dispatched registered extension commands consistently across classic TUI and RPC, bounded directory fingerprinting for `ls`/`find`/`grep`, rejected incomplete compaction summaries and bounded compaction stream drainage, fenced session reuse after interrupted plan checkpoints, preserved encoded bytes across writable pipelines, and closed the persistent-process `SIGKILL`-vs-`EPIPE` pipe-teardown race.

## [v0.9.0] — 2026-11-21 — Release

A major feature and hardening wave on top of `v0.8.0` (~887 commits). Adds native `/goal` workflows across both terminal stacks and RPC/SDK, the `pi web` browser companion (`--terminal` mirror + TLS 1.3 + scannable QR), project memory learning (`/memory sync`), `--wait-async` background print loops, shared session-tree cost caps (`--warn-cost`/`--max-cost`), ACP session forks/live steering/editor-buffered file tools/native audio-video prompts, native MCP OAuth/SSE/form & URL elicitation, live model discovery v2 (`models.fetched.json`, `/fast ultrafast`), live `/rules` stream rules, `grep` exclusions and URL search, `SnapCompact`, real `better-sqlite3`/`axios`/`zod`/`node:readline` extension shims, `wasmtime 48.0.10` (0 RUSTSEC advisories), Minisign signature verification in `install.sh`/`pi update`, and fixes the live `openai-codex` default model (`gpt-5.6-sol`) and DSR `VERGEN_GIT_SHA` provenance.

Requires a minor SemVer bump (`0.9.0`) because four `pi::sdk` types marked Stable in `docs/sdk.md` added public struct fields or adjusted signatures (see **Changed**).

### Added

- **Native `/goal` mode across FrankenTUI, classic TUI, SDK, and RPC.**
  Run budgeted multi-turn autonomous objectives with continuation, budget revisions, interrupted-run reconciliation without replay or budget resets, and RPC/SDK lifecycle hooks (`RpcGoalOp`, `RpcGoal`, `RpcGoalModeState`, `RpcGoalResult`).
- **Mobile Web Remote (`pi web` / `pi --web`) with `--terminal` mirror, TLS 1.3, fail-closed LAN bind gate, and scannable terminal QR.**
  Serves the browser companion and live terminal mirror (`pi web --terminal`), supports `--web-tls-cert` and `--web-tls-key` over `asupersync` TLS 1.3 (`rustls`), fails closed on non-loopback `--web-bind` unless paired with TLS or `--web-allow-insecure-lan`, and renders an ISO/IEC 18004 QR Model 2 matrix using Unicode half-blocks (`▀`/`▄`/`█`).
- **Project memory learning and consolidation (`/memory sync`).**
  Extracts and consolidates durable project facts from completed sessions (`autoExtract`, `extractEveryTurns`, branch-aware checkpoints) and exposes `AgentSessionHandle::sync_memory`.
- **Background print-mode follow-ups (`--wait-async` / `async.printWake`).**
  `pi -p --wait-async` waits for owned background subagent/job completions and executes follow-up turns within `--max-time` bounds instead of exiting while background tasks are still running.
- **Shared session-tree model spend limits (`--warn-cost`, `--max-cost`).**
  Enforces per-session and shared session-tree budgets via CLI flags or `session.warnCost`/`session.maxCost` with durable `.pi-cost-*.json` billing journals that persist late model charges to their source sessions and reject stale lock identities.
- **ACP session forks, live steering, editor-buffered file tools, editor terminals, and native media.**
  Added `session/fork`, `_session/steering` live steering, `fs/read_text_file` & `fs/write_text_file` routing through editor buffers, foreground bash in negotiated editor terminals, native audio/video editor prompts, `configOptions` model selectors, persistent project session directories by default unless `--no-session` is passed, trust-gated extension loading (`ExtensionPolicy::evaluate_startup_trust`), and `mcp_servers` updates during `session/load` with deterministic `-32602` invalid-transport errors.
- **MCP OAuth, legacy HTTP SSE transport, interactive form/URL elicitation, and project discovery controls.**
  Added native HTTP OAuth with durable credential lifecycle and cancellable auth in both TUI stacks, legacy HTTP SSE transport, user-approved form and URL elicitation (`--mcp-config`, `/mcp reauth` stale header repair, `/mcp unauth`), task-augmented tools, and `mcp.enableProjectConfig` project discovery settings.
- **Live model discovery v2 (`models.fetched.json`) and `/fast ultrafast` service tiers.**
  Discovers and persists `supported_reasoning_levels`, reasoning aliases, and `service_tiers` (`--fetch-models`, `--refresh-models`, `--persist-models`), enabling `/fast ultrafast` selection and `/effort` & `/models` command spellings across both terminal stacks.
- **Live `/rules` stream rules and in-place `/handoff`.**
  Enforces user-configured stream rules and corrections during live model generation (`/rules`) and runs native in-place context handoff in both terminal UIs and SDK/RPC.
- **Ordered `SnapCompact` and configurable automatic compaction policies.**
  Added budgeted `SnapCompact` with native archive preservation across saves plus configurable `compaction.thresholdPercent` and `compaction.methodOrder`.
- **`grep` path exclusions (`!glob`), internal document URLs, and HTTP(S) search; archive/video `read` support.**
  `grep` prunes scoped `!glob` exclusions consistently across native and external backends and searches internal document and HTTP(S) resources; `read` navigates bounded TAR/gzip/PAX/GNU source archives and local video metadata/frame previews; `/review` supports hosted GitHub pull requests and GitLab merge requests.
- **Persistent optional-tool settings and progressive `xdev` tool discovery bijection.**
  Added `tools.enableEval`, `tools.enableGithub`, `tools.enableSecurityScan`, `tools.enableSubagent`, and `tools.loadMode.<name>` settings; aligned `TOOL_TIERS` in exact 1:1 bijection across all 36 built-in tools (`BUILTIN_TOOL_NAMES` + `subagent`), surfaced `discoverable_index()` in system prompts, synced activated tools into `Agent::extend_tools` mid-session, and added `debug.extraAdapters` / `debug.allowCustomAdapters` with `DAP_ADAPTER_BLOCKED` diagnostics.
- **Real extension runtime shims (`better-sqlite3`, `axios`, `node:readline`, imported native tool factories) and prebaked QuickJS bytecode.**
  Backed `better-sqlite3` with native SQLite, replaced the `axios` stub with a real HTTP adapter, added `node:readline` subprocess protocol streams, wired `createReadTool`..`createLsTool` factories to native host tools, precompiled the `pi` bridge and static virtual modules once per process via `rquickjs::Module::write` + `Bundle`, and gated unreached research controllers behind the opt-in `experimental-controllers` Cargo feature.
- **`eval` workpool pipelines, structured extraction, and persistent CommonJS realms.**
  Added streaming JavaScript and Python workpool map/reduce pipelines with bounded retries, recoverable acknowledgments, schema-validated extraction, and workspace CommonJS module loading in retained JS realms.
- **Provider capability introspection and agentic tool-use parity across GitLab Duo, Cursor, Copilot, and Codex OAuth.**
  Added `ProviderCapabilities` (`pi::sdk::ProviderCapabilities`), wired multi-turn history and `<pi_tool_call>` tool execution (`StopReason::ToolUse`) for `GitLabProvider` and streaming `CursorProvider`, forwarded model reasoning/vision/cost metadata plus live `AuthStorage` reload on Copilot's Chat Completions route, added DeepSeek text-encoded tool-call recovery, and implemented `openai-codex` OAuth refresh.
- **FrankenTUI extension `dataDir`, terminal inline image sizing, and complete `KeyAction` wiring.**
  Exposed per-extension persistent `ctx.dataDir` / `pi.dataDir`, wired print-mode TTY `render_inline` to honor `terminal.show_images` and live terminal column width (while interactive TUI/FrankenTUI renders cell-safe attachment badges), surfaced startup session-recovery diagnostics, and connected all 15 previously inert `AppAction` keybindings (tree navigation, session rename/pin/export/share, retry, reload, thinking toggle, editor launch, background job inspector, subagent overlay).
- **Segmented `SessionStoreV2` live synchronization.**
  Opt-in `sessionStore: "v2"` (`PI_SESSION_STORE=v2`) atomically maintains `.v2` segments, sidecar offset indexes, manifests, and clean `source-state.json` lineage markers alongside canonical JSONL saves and appends without startup full-replay stalls.
- **DSR recipe `wasm-host` gates, automated DSR contract sync (`check_dsr_contract_sync.py`), and `pi doctor --only swarm` DSR drift check.**
  Added `--keep-going` and `--features wasm-host` Clippy/test lanes plus `check_readme_evidence_freshness.py` (with embedded `generated_at` freshness and metadata binding) and `check_dsr_contract_sync.py` to `.dsr/repos.yaml` (`11` fail-closed quality checks), aligned `.dsr/repos.d/pi_agent_rust.yaml` to `build_profile: dist` with fail-closed `PI_REQUIRE_GIT_SHA=1`, documented all 43 RPC commands in `docs/rpc.md` with an automated parity test, and added host DSR drift detection to `pi doctor`.

### Changed

- **Breaking (`pi::sdk` SemVer surface).** Audited against `git diff v0.8.0..HEAD -- src/sdk.rs src/lib.rs`:
  - `pi::sdk::SessionOptions` added public fields `prewalk`, `out_enabled`, `out_default_enabled`, `workspace_trust_guard`, `warn_cost`, `max_cost`, `cost_budget`, `mutation_recorder`, and `startup_bootstrap` (callers constructing `SessionOptions` must include `..SessionOptions::default()`).
  - `pi::sdk::RpcSessionStats` added `context_tokens` and `context_window`; `pi::sdk::RpcBashResult` added `capture`.
  - `AgentSessionHandle::set_max_tokens` changed from `pub const fn` to `pub fn`.
  - Crate-root internal modules in `src/lib.rs` are now marked `#[doc(hidden)]`, sealing the documented SemVer surface to `pi::Error`, `pi::PiResult`, and `pi::sdk`, and gating `ExtensionDispatcher` and `hostcall_io_uring_lane` behind `experimental-controllers`.
  - Additive `pi::sdk` exports: `AgentCx`, `ApprovalMode`, `ApprovalState`, `AutoCompactionMethod`, `CompactionReader`, `PlanChange`, `PlanMode`, `PlanPersistence`, `SessionPlanReview`, `SdkStartupBootstrap`, `ToolFactoryContext`, `ExplicitBuiltinTools`, `RpcGoalOp`, `RpcGoal`, `RpcGoalModeState`, `RpcGoalResult`, `ProviderCapabilities`.
- **Live default model priority (`PROVIDER_DEFAULT_MODELS`).**
  Prioritized live-supported `openai-codex/gpt-5.6-sol` (`gpt-5.6-terra`, `gpt-5.6-luna`), `openai/gpt-5.6`, and `anthropic/claude-sonnet-4-6` ahead of retired ChatGPT Codex IDs (`gpt-5.1`..`gpt-5.5`, which now return HTTP 400 `model_not_found` on ChatGPT accounts while remaining resolvable via explicit `--model` opt-in). Enforced bijection with `README.md` via automated parity tests and added `--check-defaults` to `scripts/perf/run_provider_live_e2e.py`.
- **Distinct cost-cap exit code (`EXIT_CODE_COST_CAP = 5`).**
  Print/JSON runs halted by `Error::CostCap` now exit with status `5`, preserving status `3` exclusively for non-interactive approval unavailability, and explicit `--skill` / `--prompt-template` / `--theme-path` load failures exit with status `4`.
- **64 MiB default audio/video attachment cap (`media.maxBytes`) and sidecar/Gemini Files staging.**
  Now that session persistence stores binary attachments in content-addressed `.blobs/<sha256>` sidecars and stages oversized payloads via the Gemini Files API, `DEFAULT_MEDIA_MAX_BYTES` defaults to `64 MiB` (`67_108_864` bytes) across CLI `@file`, `read_media`, RPC, SDK, and interactive frontends ([#225](https://github.com/Dicklesworthstone/pi_agent_rust/issues/225)).
- **Explicit `--tools` initial-schema promotion and `pi --list-providers` / `pi doctor` capability reporting.**
  Tools explicitly selected via `--tools` are promoted to `LoadMode::Essential` in the initial schema without requiring an `xdev` hop, and `pi --list-providers` plus `pi doctor` now report per-provider `ProviderCapabilities` (`multi_turn`, `tool_use`, `streaming`, `vision`).
- **Type-erased extension futures (`WasmExtensionHandle` + `JsExtensionRuntimeHandle`).**
  Type-erased WASM component instances and extension runtime `TimeoutFuture` boundaries so downstream SDK/test crates compile cleanly under `--features wasm-host` at `rustc`'s default `recursion_limit = 128`.
- **Honest Node/npm compatibility shims and real `npm:zod` validation.**
  Replaced silent fake-success stubs in `node:zlib`, `node:http2`, `node:tls`, `node:net`, `node:dgram`, `node:vm`, `node:worker_threads`, `node:cluster`, `node:inspector`, `node:dns`, `node-pty` (`write`/`resize`/`kill`), and `chokidar` (`add`/`unwatch`/error events) with fail-closed `ERR_PI_SHIM_UNSUPPORTED_OPERATION` errors, and replaced the permissive `npm:zod` stub with recursive runtime validation (`safeParse`/`parse` rejecting invalid inputs with structured `ZodError.issues`).
- **Precomputed fast-opcode hashes and honest `HostcallReactorMesh` scope.**
  Precomputed static op-only fast-opcode `(params_hash, args_shape_hash)` digests (2 → 0 SHA-256 calls) and common flat tool `args_shape_hash` digests (2 → 1 SHA-256 calls) in `src/extensions/protocol.rs`, and aligned `README.md` to describe `HostcallReactorMesh` accurately as an opt-in telemetry/backpressure harness (`enable_hostcall_reactor`) rather than default production scheduling.
- **Two-tier `budget_summary.json` freshness gate (`tests/release_evidence_gate.rs`, `scripts/release_gate.sh`).**
  Per-commit structural checks remain 100% fail-closed on stale `claim_ready` summaries, future timestamps, count mismatches, and forged lineage while admitting structurally valid `blocked`/`NO_DATA` summaries aged >168h; `scripts/release_gate.sh` exports `PI_RELEASE_GATE_STRICT_FRESHNESS=1` to enforce strict 168h calendar freshness on every release cut.

### Fixed

- **Shipped `pi --version` printing `(unknown ...)` on detached/gitless build hosts.**
  `build.rs` now resolves canonical 40-hex commit SHAs from `PI_BUILD_GIT_SHA`, `VERGEN_GIT_SHA`, or `git rev-parse HEAD` and fails closed when `PI_REQUIRE_GIT_SHA=1` (enabled in `.dsr/repos.d/pi_agent_rust.yaml`) while keeping crates.io source tarballs building cleanly.
- **Plain-host `pi doctor` failures (`#267`) and read-only SQLite session loading (`#250`).**
  Made development swarm diagnostics strictly opt-in (`pi doctor --only swarm`, [#267](https://github.com/Dicklesworthstone/pi_agent_rust/issues/267)), hardened settings validation, and allowed loading read-only SQLite session archives without requiring writable WAL sidecars ([#250](https://github.com/Dicklesworthstone/pi_agent_rust/issues/250)).
- **User-reported reliability and platform fixes (`#257`, `#262`, `#264`, `#271`, `#279`, `#282`).**
  Fixed LSP fixture stdin handling under `dash` ([#262](https://github.com/Dicklesworthstone/pi_agent_rust/issues/262)), persisted extension `ctx.dataDir` and startup warnings ([#279](https://github.com/Dicklesworthstone/pi_agent_rust/issues/279)), handled authenticated HTTPS proxies with independent origin TLS, streamed all native subagent tasks through bounded stdin, exposed real filesystem metadata to extension caches, and closed related session/ACP/TUI defects ([#257](https://github.com/Dicklesworthstone/pi_agent_rust/issues/257), [#264](https://github.com/Dicklesworthstone/pi_agent_rust/issues/264), [#271](https://github.com/Dicklesworthstone/pi_agent_rust/issues/271), [#282](https://github.com/Dicklesworthstone/pi_agent_rust/issues/282)).
- **Clap-derived CLI flag pre-parser (`--wait-async`).**
  Replaced the hand-maintained `known_long_option()` flag list in `src/cli.rs` with introspection over `Cli::command()`, fixing `Unknown option: --wait-async` while still isolating dynamic extension flags.
- **Lock-free optimistic concurrency control (OCC) for RPC `rewind`.**
  Refactored `run_rpc_rewind` into a cancellable 3-phase read/persist/validate-commit pipeline so `abort` and state reads remain responsive during slow saves and concurrent session mutations abort cleanly without partial state corruption.
- **Live `/login` and `/logout` credential refresh across active sessions.**
  Interactive `/login` and `/logout` flows now reload `AuthStorage` and rebuild the available model list immediately without requiring a process restart.
- **Hostcall service-latency & overload telemetry and Gibbs-Candès ACI step sign.**
  Wired real `started_at.elapsed()` hostcall service latency, inter-arrival `interval_ms`, and reactor queue saturation into `ExtensionManager` ACI/CUSUM/BOCPD controllers, fixed the inverted `adaptive_alpha` update direction under miscoverage spikes, and eliminated duplicate SHA-256 arena hashing during QuickJS bytecode cache population.
- **WASM extension slash-command dispatch.**
  `ExtensionManager::execute_interaction_with_abort` now routes `/slash` invocations to loaded WASM components via `WasmExtensionHandle::handle_slash` across FTUI, classic TUI, RPC, and SDK surfaces.
- **`agent_hub` steering queue `flock` release across concurrent subprocess forks.**
  `append_steer_line` and `poll_steer_file` now explicitly call `File::unlock` (`LOCK_UN`) via `SteerLockGuard` before closing `.steer.lock`, preventing duplicated descriptors inherited during a concurrent `fork()`-before-`execve()` window from holding the queue lock open.
- **Installer on a stock Mac.** `install.sh` required an `xz` program before
  extracting a release archive. macOS has none unless Homebrew or MacPorts
  installed one, and its `tar` reads xz without it, so the documented install
  command stopped with "xz is not available to extract
  pi-darwin-arm64.tar.xz" after the checksum had verified. The installer now
  lets `tar` decide and reports a missing `xz` only when extraction fails
  ([#263](https://github.com/Dicklesworthstone/pi_agent_rust/issues/263)).
  The fix is in the installer on `main`, so it applies to every release.
- **Installer on Ubuntu 22.04 and Debian 12.** `install.sh` matched SHA-256
  digests with the awk pattern `/^[0-9a-fA-F]{64}$/`. The default awk on
  those systems, mawk 1.3.4 20200120, has no interval expressions, so the
  pattern never matched and every install stopped with "Checksum sidecar for
  pi-linux-amd64.tar.xz does not contain one usable SHA-256 digest". The
  installer now checks the length and the characters separately, and
  `tests/installer_regression.sh` rejects interval expressions in its awk
  and grep patterns
  ([#265](https://github.com/Dicklesworthstone/pi_agent_rust/issues/265)).
- **`pi self-update` with large release binaries.** The updater downloaded
  at most 64 MiB and treated a larger binary as missing, so it stopped with
  "No compatible binary candidate found" for v0.8.0 on Linux x86_64, macOS
  Intel and Windows, whose binaries are 70 to 78 MB. The limit is now
  256 MiB, and a response that declares a larger `Content-Length` is
  refused before it is read. This takes effect only in builds that contain
  it: v0.7.1 and v0.8.0 users on those platforms run the installer once
  ([#266](https://github.com/Dicklesworthstone/pi_agent_rust/issues/266)).

### Security

- **Startup Merkle `package-lock.json` verification and streaming digest hardening.**
  `PackageManager::ensure_installed_packages_verified` now verifies installed package trees at startup against `package-lock.json` using 64 KiB streaming CRLF-normalized SHA-256 digests without unbounded file buffering, rejecting escaping symlinks (`..` or external targets) fail-closed.
- **Zero RUSTSEC advisories across workspace and fuzz lockfiles (`wasmtime 48.0.10`).**
  Upgraded optional `wasmtime` to `48.0.10` (remediating GH [#258](https://github.com/Dicklesworthstone/pi_agent_rust/issues/258) / `RUSTSEC-2026-0422`, `0423`, `0424`, `0566`–`0573`, and prior Wasmtime advisories), dropped the unused `pprof` `flamegraph` feature, updated semver-compatible direct and transitive lock entries (`clap`, `clap_complete`, `arboard`, `serde_json`, `regex`, `sha2`, `uuid`, `win32job`, `rustls`, `webpki`, `zstd`, `pulldown-cmark`, `rustix`, `tokio`), and synchronized `fuzz/Cargo.lock` (`0` advisories in `cargo audit`).

## [v0.8.0] — 2026-10-13 — Release

A feature release on top of v0.7.1. Prompts can carry native audio and video;
a resumed session runs in the workspace it was saved in; ACP editors can
reopen saved sessions and attach MCP servers; and the classic stack and ACP
get the retry, failover and persistence fences that the default stack, print
mode and RPC already had. Much of the rest hardens tool-call handling, LSP,
MCP and process ownership. Published binaries are now built for speed
rather than size, and the default interface no longer stops redrawing when
frames are slow, as they are during a long reasoning block.

A minor release because three library items that `docs/sdk.md` marks Stable
changed incompatibly (see **Changed**). The CLI gains one flag
(`--session-workdir`) and loses none; settings gain one key
(`http.proxyLoopback`) and lose none. Session files written by earlier
releases open unchanged. The reverse no longer holds for every session: a
JSONL session that v0.8.0 saves with an image, audio or video payload over
64 KiB keeps that payload in a sidecar directory, which v0.7.1 and earlier do
not read.

### Changed

- **Breaking (library API).** Three items that `docs/sdk.md` marks Stable
  changed incompatibly:
  - `pi::sdk::SessionOptions` gained two public fields,
    `model_scope: Option<Vec<String>>` and
    `max_time: Option<std::time::Duration>`, both `None` by default. Code
    that builds the struct by listing every field must add them; code that
    ends the literal with `..Default::default()` is unaffected.
  - `pi::sdk::AgentSessionHandle::mount_mcp_server_tools_if_absent(&mut self,
    server_name: &str) -> usize` was removed. Call
    `refresh_mcp_server_tools(&mut self, server_name: &str) -> usize`
    instead. It is not a pure rename: besides mounting missing tools it gives
    already-mounted tools the server's current schemas and removes tools the
    server no longer offers, and the returned count is wrappers added,
    replaced or removed (it was wrappers added).
  - `pi::sdk::Agent::restore_secrets_inbound(&self, tool_call: ToolCall)`
    returns `Result<ToolCall>` (was `ToolCall`). It fails with
    `PI_SECRET_JSON_RESTORE_KEY_COLLISION` when restoring placeholders would
    merge two distinct argument keys, and with `PI_SECRET_JSON_DEPTH` when
    the arguments are nested too deeply. Callers must handle the error.

  The Stable trait `pi::sdk::Tool` gained four methods
  (`execute_with_auxiliary_privacy`, `effects_for_input`, `bind_model_scope`,
  `mcp_manager`); all have default bodies, so existing implementations
  compile unchanged.
- **SDK turns are owned until they are saved.** Dropping an admitted
  `prompt*` or `continue_turn*` future now fences the handle exactly as a
  failed session save does: later prompts return an error until a new or
  resumed session replaces the handle. To cancel and keep the handle, abort
  through the `AbortSignal` and await the outcome. The fence now applies at
  every entry point, including an image prompt whose retry cannot be saved.
  `mark_checkpoint`, `rewind_to_checkpoint`, `rewind_to_user_message` and
  retry preparation save their change before replacing the live
  conversation, and a failed save leaves it as it was. `prepare_retry()`
  refuses a turn that holds images or media; use `prepare_retry_content()`.
  The typed `on_stream_event` hook now receives the provider's terminal
  `Done`/`Error` events.
- **`Agent::set_provider` resets image support.** Installing a provider
  object directly now turns the agent's image-input capability off (thinking
  and the tool-call dialect were already reset), because a bare provider
  carries no catalog metadata. Embedders that swap in a provider for a
  vision model must call `set_model_accepts_images(true)` afterwards, or
  images reach the model as a "does not support image input" placeholder.
  Model switches made through the CLI and the SDK's own selection paths
  restore the capability themselves.
- **SDK RPC client (`RpcTransportClient`).** Requests and prompts no longer
  block the caller's executor while waiting on the subprocess pipes.
  Dropping an in-flight request or prompt future closes the connection and
  stops the subprocess tree: reconnect before the next request, or abort the
  turn with `RpcControlHandle::abort()` and keep polling to keep the
  connection. An acknowledgement must carry a boolean `success`; a
  mismatched or duplicate prompt acknowledgement closes the connection. One
  JSON line may be 128 MiB (was 8 MiB) and the pre-acknowledgement buffer
  256 MiB (was 4 MiB), to fit echoed native media.
- **Library items outside `pi::sdk`** are not covered by SemVer, but
  embedders that reach into them should know: `pi::compaction::compact`,
  `compact_auto` and `summarize_entries`, and
  `pi::checkpoint::summarize_span`, take `&StreamOptions` where they took
  `api_key: &str`, plus a trailing `&CompactionPrivacy`; `compact_local` and
  `compact_shake` take a trailing `&CompactionPrivacy`;
  `ExtensionHostActions::compact_session` takes a second
  `ExtensionCompactionOptions` argument; `pi::tools::ProcessedFiles` and
  `pi::app::InitialMessage` replace `images: Vec<ImageContent>` with
  `attachments: Vec<ContentBlock>`; and `pi::http::proxy::HttpSettings` (the
  type of the Stable `Config.http` field) gained
  `proxy_loopback: Option<bool>`.
- **Resumed sessions run in their saved workspace.** `pi --session`,
  `--continue` and `--resume` now resolve the session's saved working
  directory before loading project settings, trust, tools or extensions, and
  use it instead of the directory pi was started from. Project resources,
  prompt files, MCP configuration, credential commands and tool paths
  resolve there, and the session's saved additional roots are restored. If
  the saved directory is gone, startup stops with
  `PI_SESSION_WORKDIR_UNAVAILABLE` rather than using the current directory:
  pass `--session-workdir <PATH>` together with `--session` to attach the
  session to its new location. `--no-session` and read-only modes are
  unaffected. In the SDK, omit `SessionOptions::working_directory` when
  resuming to follow the saved workspace; a value naming a different
  directory fails with `PI_SESSION_WORKDIR_MISMATCH`. A running classic or
  RPC session refuses to switch or fork to a session of another workspace;
  start a new `pi --session ...` process instead. `--continue`, `--resume`
  and the session pickers list a reattached session under its new workspace.
- **Large attachments are stored beside the session file.** When a JSONL
  session is saved, each image, audio or video payload over 64 KiB is written
  once to `<session>.jsonl.blobs/<sha256>` and the JSONL line keeps a
  `$piBlob` reference. Copy or back up the `.jsonl` file together with its
  `.blobs` directory, and rename the directory if you rename the file. A
  missing or corrupt blob stops the session from opening with
  `PI_SESSION_ATTACHMENT_INVALID` instead of being skipped. Forks and HTML
  exports are self-contained, deleting a session removes its blobs, and
  nothing else garbage-collects them. Older releases do not read these
  references from JSONL, so do not reopen such a session with v0.7.1.
- **Windows: commands are contained at creation, and Windows source builds need
  nightly.** The bash tool, background jobs, subagents, MCP and language
  servers, the browser, debug adapters and the SDK's RPC subprocess join their
  kill-on-close Job as part of process creation (`ProcThreadAttributeList` /
  `spawn_with_attributes`), so a child cannot start descendants before it is
  contained, and a command is refused when its Job cannot be set up. Because
  the crate enforces `#![forbid(unsafe_code)]`, Windows targets enable the
  unstable std feature `windows_process_extensions_raw_attribute` (Rust issue
  #114854) until stabilized: building `pi` for a Windows target requires a
  nightly toolchain (the repository pins `nightly-2026-08-31`). Non-Windows
  targets are unaffected and `rust-version` stays 1.95.
- **Installer.** `install.sh` reads the latest version from the `tag_name`
  field of GitHub's release metadata whether the JSON is compact or
  pretty-printed; with compact JSON it used to select the release body and
  fail (#253). `--source-dir <DIR>` (which implies `--from-source`) now
  installs a local checkout without contacting GitHub: no release lookup,
  no network preflight and no `git` requirement. It always rebuilds, instead
  of skipping because the previous install recorded the same version.
- **Loopback model servers bypass the proxy.** Requests to `localhost`,
  `127.0.0.0/8`, `::1` and IPv4-mapped loopback addresses now go direct even
  when an HTTP or SOCKS proxy is configured, so the `NO_PROXY` entries
  v0.7.1 needed for Ollama or LM Studio are no longer required. Set
  `"http": { "proxyLoopback": true }` (also `proxy_loopback`) to send
  loopback traffic through the proxy; `NO_PROXY` and `http.noProxy` still
  take precedence. Bash children now receive only HTTP proxy endpoints as
  `HTTP_PROXY`/`HTTPS_PROXY`. With a SOCKS proxy their inherited proxy
  variables are left alone, so an authenticated `ALL_PROXY` keeps its
  credentials; a SOCKS proxy set only in pi's settings or `PI_*_PROXY` no
  longer reaches child tools.
- **Retry and failover on the classic stack and in ACP.** `pi --classic` and
  ACP editor sessions now run turns through the same recovery driver as the
  default stack: same-provider retries, `retry.fallbackChains`, restoration
  of the primary model after its cooldown, and the persistence fence. A
  fallback chain that the classic stack silently ignored now runs there.
  Explicitly choosing a model, including the active fallback, ends automatic
  restoration, and that choice is saved. Print mode and RPC keep a system
  prompt that an extension selected for the turn through retries and
  fallback hops, and RPC rebuilds failover state after `switch_session` and
  `fork`.
- **ACP sessions honor the launch flags.** `--provider`, `--model`,
  `--models`, `--thinking`, `--api-key`, `--tools`, `--no-tools`,
  `--system-prompt`, `--append-system-prompt`, `--no-context-files`,
  `--hide-cwd-in-prompt`, `--max-tool-iterations` and `--max-time` now reach
  every editor session. An unreadable prompt file rejects session creation.
- **`--no-tools` means no built-in tools.** `--no-tools`, and an empty
  `enabled_tools` list in the SDK, now also remove the tools that settings
  turn on. Tools from explicitly loaded extensions and MCP servers still
  mount. Plan mode cannot start in such a session: `--plan-mode` prints a
  warning and `/plan` reports `PLAN_TOOLS_DISABLED`.
- **A model scope emptied by provider settings is an error.** When every
  model matched by `--models` or the workspace's model scope belongs to a
  disabled provider, startup fails with `MODEL_SCOPE_DISABLED` instead of
  selecting an unrelated model. The check runs after extensions register
  their providers.
- **Default stack: extension commands take precedence.** A command that an
  extension registers now wins over a built-in of the same name (`/plan`,
  `/status`, `/todos`, `/branch`, ...). Registrations are refreshed after a
  session is replaced and after `/reload`.
- **A time cap stops queued work.** When `--max-time` ends a turn, queued
  steering and follow-up messages are no longer started automatically on
  either terminal stack or over RPC; they stay queued until you send or
  retry. RPC also skips automatic compaction after a capped turn.
- **Tool calls are validated as a whole batch.** Before any approval prompt,
  hook or tool runs, every call in a reply must have a non-blank, unique id,
  a non-blank name and JSON-object arguments; otherwise none of the batch
  runs (`PI_TOOL_CALL_PROTOCOL`). The provider adapters apply the same rule
  while streaming: OpenAI Chat, Azure and OpenAI Responses/Codex reject a
  response with missing, duplicate or contradictory call identities or
  malformed arguments, and Gemini and Vertex reject a response whose finish
  reason reports a failure. A valid sibling of a malformed call is no longer
  executed.
- **Extension provider streams must agree with what they streamed.** The
  terminal message may not drop or retype a block, or change completed text,
  thinking, tool arguments, ids, names or signatures. A tool call may not
  change its id or name mid-stream or reuse an id at a second content index,
  and text deltas must match the cumulative text. Previewed content is
  limited to 32 MiB per stream. A successful reply that ends with `stop` but
  contains complete tool calls is now treated as `toolUse`, and the calls
  run.
- **Signed assistant content is replayed verbatim only to its own model.**
  v0.7.1 sent provider-signed content unchanged to whichever model was
  active. An exact match of API, provider and model is now required. After a
  model switch, earlier content is screened like other text, and its
  signature fields, and on OpenAI Responses its reasoning and item ids, are
  left out of the request; Bedrock reasoning follows the same rule. The
  stored session is not modified, so switching back restores exact replay.
  In `obfuscate` mode, numbers and other JSON primitives in a model's own
  tool-call arguments keep their type when replayed to that same model.
- **Secret screening covers auxiliary requests and memory.** The advisor
  and `/btw` apply the configured `secrets` policy, including
  `extra_patterns`, `block` mode and values the session already holds in its
  vault. Compaction (manual, automatic, background, rewind, branch and
  extension-driven) and memory reflection are screened the same way. Memory
  facts, tags and learned skills are redacted irreversibly with the shared
  detector before they are stored, even when `secrets.mode` is `off`. When
  restoring placeholders in tool-call arguments would merge two distinct
  keys, the call is refused before approval.
- **Detector ruleset v6.** OpenAI and Anthropic `sk-` keys are now found
  directly after a literal control escape such as `\n` or `\t` in escaped
  text (JSON strings, debug-formatted crash bundles). Keys inside ordinary
  identifiers are still not matched.
- **Hub service logs are capped.** Each service run keeps the first 16 MiB
  of raw output. Pi keeps draining the service after that, so readiness
  checks, live tails and PTY input continue; `logs`, `ps` and `describe`
  report `logCapture` byte counts and truncation.
- **Context estimates.** Audio counts as 32 tokens per second and video as
  300 tokens per second when the container reports a duration (it was sized
  by encoded bytes); text containing a literal control-token spelling such
  as `<|endoftext|>` is counted as ordinary text; and the fallback estimate
  in builds without `bpe-tokens` rounds up. These move the point at which
  automatic compaction starts.
- **Published binaries are optimized for speed.** Release binaries were built
  with `opt-level = "z"` (size). They are now built with a new `dist` Cargo
  profile: the same fat LTO, single codegen unit, `panic = "abort"` and
  stripping, with `opt-level = 3`. Measured on Linux x86_64 with the same
  source built both ways, in interleaved runs: the binary is 43% larger
  (78.0 MB against 54.7 MB) and takes 25% less time to process a
  20,000-delta streamed response in print mode, 25% less for a complete RPC
  turn with a tool call, and 15% less to start. Against the published
  v0.7.1 binary, the published v0.8.0 binary takes about a fifth less time
  on those workloads.
  `cargo build --release` and `cargo install` still use the size-budgeted
  `release` profile; build with `--profile dist` to match the published
  binaries.
- **Dependencies.** `fsqlite` 0.4.10 (from 0.3.18): it is built on
  `asupersync` 0.5, the version pi already uses, so the second copy of
  `asupersync` (0.4.11) leaves the build. `ftui` and `ftui-extras` 0.9.0
  (from 0.7), `rich_rust` 0.2.3, and a refresh of the semver-compatible
  dependencies. `charmed-bubbletea` and `charmed-bubbles` are pinned to
  exactly 0.2.0: 0.2.1 through 0.2.4 hide the wrapped tail of long
  classic-stack status lines. `asupersync` stays on 0.5.0, the newest
  published release. `wasmtime` stays on 47 behind the optional `wasm-host`
  feature, which release binaries do not enable
  ([#258](https://github.com/Dicklesworthstone/pi_agent_rust/issues/258)).

### Added

- **Native audio and video in prompts.**
  `pi @voice.wav @clip.mp4 "Compare these recordings"` attaches audio and
  video (`.mp4`, `.mov`, `.webm`, `.mp3`, `.wav`, `.flac`, `.ogg`, `.m4a`;
  5 MiB per file by default) alongside images, in argument order, on both
  terminal stacks. Gemini-family providers receive the media natively; other
  providers receive a `[media omitted: ...]` placeholder, and the session
  keeps the attachment. Attachments survive retry, failover and `/retry`.
- **`--session-workdir <PATH>`** attaches an existing `--session` to a
  moved project directory, saves that attachment, and resumes there.
- **SDK:** `AgentSessionHandle::prompt_with_content`,
  `prompt_with_content_with_abort` and `prompt_controlled_with_content` send
  ordered text, image, audio and video blocks;
  `SessionTransport::prompt_with_content` and
  `RpcTransportClient::prompt_with_content` /
  `prompt_with_content_streaming` do the same over either backend.
  `prepare_retry_content` returns an abandoned turn with its attachments;
  `retry_policy` and `set_retry_policy` read and change the retry policy of
  a live handle. `MediaContent` is exported from `pi::sdk` and has
  `duration()`. `SessionOptions::model_scope` takes the patterns `--models`
  takes, and `SessionOptions::max_time` sets a wall-clock run limit.
  `ToolRegistry::without_builtins` builds a registry with no built-in tools.
- **RPC:** `prompt`, `steer` and `follow_up` accept a `media` array, or an
  ordered `content` array of text, image and media blocks.
  `set_output_mode` switches a connection to `compact` output, in which
  image and media payloads become attachment references and `message_update`
  events carry deltas only; `get_attachment` reads a referenced payload in
  byte ranges. `get_state` reports `outputMode`. The default `full` output
  is unchanged.
- **ACP:** prompts may contain images and embedded editor context;
  `session/load` replays a saved session's selected branch to the editor and
  `session/resume` reopens it without replay; `session/list` merges saved
  and live sessions and pages 50 at a time with opaque cursors; MCP servers
  that the editor supplies for a session (stdio and HTTP) connect behind
  pi's trust check with per-tool editor approval, managed with
  `/mcp list | refresh | inspect NAME | trust NAME | deny NAME | test NAME`;
  tool results keep their images, audio and video in editor updates.
- **Default (FTUI) stack:** `/skillful [on|off|status]` removes the skills
  listing from the system prompt or puts it back; `/settings` or F2 opens an
  editor for retry and fallback, automatic compaction, steering and
  follow-up delivery, image resizing, thinking visibility, transcript
  spacing, the double-Escape action and completion menu height, and saves
  each change; new sessions are named automatically by the model configured
  for the `tiny`/`smol` role after their first saved exchange.
- **LSP:** the `lsp` tool's `project_diagnostics` action asks the language
  server for its whole-workspace diagnostics, including files that are not
  open (servers that advertise `workspaceDiagnostics`); workspace `symbols`,
  `references`, `definition`, `type_definition`, `implementation` and
  project diagnostics accept results the server streams in parts; semantic
  completion expands named snippet variables, with values supplied through
  `snippetValues`.
- **Browser tool:** `list_frames` discovers nested cross-process iframes,
  and snapshots, accessibility inspection, evaluation, selector waits,
  typing, native clicks and scrolling work inside them; `select_option`
  selects options of a `<select>` by value, label or index and verifies the
  result; `set_checked` sets a checkbox or radio to an explicit state with a
  native click, and does nothing when the state already matches.
- **Computer tool on macOS.** The opt-in `computer` tool works on macOS 14
  or newer without X11, through a bundled Swift helper run by
  `/usr/bin/swift` (Xcode Command Line Tools required): `list_displays`,
  `list_windows`, `screenshot`, `clipboard_read`, `clipboard_write`,
  `ax_tree`, `focus_window`, `mouse_move`, `mouse_click`, scrolling,
  dragging, `key_type` and `key_press`. It needs the Screen Recording and
  Accessibility permissions; see `docs/tools/computer-macos.md`.
- **security_scan:** `compare_dependencies` compares two saved dependency
  audits offline and reports, per package, what persisted, appeared or could
  not be determined; `disposition_dependencies` records `accepted_risk`,
  `false_positive` or `reopen` decisions for exact findings in a new SARIF
  file bound to the hash of the audit it reviews. `dependency_plan` also
  reads `uv.lock` (schema 1) and `poetry.lock` (1.1, 2.0, 2.1) offline, next
  to Cargo and npm lockfiles, and picks up root lockfiles of all four kinds
  when `paths` is empty. Only packages from public PyPI are inventoried;
  private indexes, direct URLs, Git, path and editable packages and local
  versions are reported as exclusions without their names or URLs. See
  `docs/tools/python-dependencies.md`.
- **Memory:** `memory.backend: "cass"` keeps the local memory bank and tools
  and adds read-only recall from the project's past agent sessions through
  an installed `cass` (Unix only). `recall` takes `includeHistory: false` to
  search the local bank alone.
- **Subagents:** native children get the `hub` tool by default and can
  message their siblings and the parent (`hub` with `op: "agent"` and the
  actions `roster`, `send` and `inbox`); an agent definition with an
  explicit tool allowlist must list `hub` to take part.
- **Extensions:** `ctx.compact(preparation, options)` accepts
  `model: { provider, id }`, `customInstructions` and `thinkingLevel`, so a
  `session_before_compact` handler can summarize with another registered
  model; the host resolves that model's endpoint and credentials (#178).
  Cancelling a running compaction from JavaScript is still not propagated.
  On Windows, `node:path` has Windows semantics (drive letters, UNC shares),
  `path.win32` and `path.posix` exist on every host, and the `node:fs` shim
  keeps UNC and extended-length roots intact (#182).
- **Release verification:** `scripts/verify_published_release.py` checks a
  published release's signed manifest and payload checksums and runs
  offline CLI checks; see `docs/published-release-checks.md`.

### Fixed

- **Providers:** on OpenAI Chat Completions and Azure, parallel tool calls
  that return images are sent as contiguous `tool` messages followed by
  their images, each labeled with its tool name and call id, instead of the
  interleaved `tool`/`user` messages that strict providers reject; images
  are no longer sent to a text-only model, and are sent again once a vision
  model is selected (#248). OpenAI Responses and Codex keep images in tool
  results. Gemini and Vertex receive all results of a parallel tool turn in
  one message.
- **Reasoning from OpenAI-compatible gateways:** reasoning streamed as
  `delta.reasoning` (OpenRouter and others) or `delta.reasoning_text` is now
  shown as thinking. Only `delta.reasoning_content` was read, so with those
  gateways pi showed nothing while the model was reasoning.
- **Gemini media:** staging counts the whole request against the inline
  budget and accepts base64 with or without padding; an upload that expires,
  is deleted, or is rejected during generation is re-uploaded once.
- **Default stack no longer stops redrawing when frames are slow.** The
  terminal library gives a frame 16 ms and does not present one that took
  longer; it also lowers render quality under load, and its lowest levels
  blank the transcript. With a long in-flight reasoning block, on a loaded
  machine or in an unoptimized build, every frame can take longer than that:
  the screen then stayed on its last frame, or went blank except for the
  editor, typed keys were not echoed and the final answer never appeared,
  while the session kept running. pi now sets that budget far above any real
  frame time, so a late frame is shown instead of dropped and render quality
  is never lowered. Measured with the real binaries in a terminal, on a
  quiet 128-core Linux host: v0.7.1 stops redrawing about 4,000 lines into
  an 8,192-line reasoning block and never shows the answer (under load, as
  early as 1,000 to 2,000 lines); v0.8.0 shows all of 8,192 and 16,384 lines
  and the answer. On an ordinary stream the two are equally fast.
- **Default stack:** wrapping a double-width character that did not fit the
  rest of a row could loop forever, freezing live reasoning and the replay
  of a resumed session (#255); files and messages given on the command line
  are submitted instead of dropped; `--models` and `--max-time` are honored.
- **Agent:** cancelling a batch of parallel tool calls keeps the results of
  calls that had already finished instead of recording them as aborted; an
  abort raised while a waiter subscribes is no longer lost; the advisor
  reviews a turn only after it is saved, and never a failed, aborted or
  time-capped one; a turn parked on a silent provider wakes as soon as the
  owner of its deadline cancels.
- **MCP:** tool lists are refreshed before each provider request, so changed
  schemas replace old ones and withdrawn or denied tools disappear;
  cancelling or timing out a queued call no longer tears down the shared
  server, and a call that was never written is not sent.
- **LSP:** a full outbound queue no longer restarts the language server:
  requests wait for capacity within their own deadline, cancellations have
  reserved capacity, and document open/change/close batches are admitted
  whole or not at all. A failed, cancelled or raced diagnostic pull returns
  an error or `LSP_DIAGNOSTICS_PENDING` rather than a cached clean result,
  also after dropped notifications. A server's `retriggerRequest: false` is
  honored, a lost reply to a server request closes the connection instead of
  hanging, and server process trees are cleaned up when a connection fails.
- **RPC:** a turn the server accepted runs to its terminal event and saves
  queued input when the client cancels.
- **ACP:** prompt and save failures reach the editor as one `session/update`
  notice, without provider bodies or file paths; a stalled or failed stdout
  no longer blocks cancellation, and final responses are flushed before
  shutdown.
- **Hub:** `stop` and `restart` wait until the old service has been
  terminated and reaped; a cancelled or abandoned service start stops that
  service; service operations no longer block the executor; reviving a
  subagent runs it again with its original task, tools, model, working
  directory and isolation instead of only registering it.
- **Subagents:** children inherit the parent's active provider and model
  unless the agent definition or the `task`/`smol` role pins one; parallel
  `isolation: "worktree"` tasks start from one snapshot of the workspace and
  apply their patches in task order; an isolated task runs in the package
  directory it was started from, not the repository root.
- **Windows:** output pipes of background jobs can be cancelled, so a child
  that keeps a pipe open no longer strands its reader (#182).
- **Handoff:** continuation briefs use only the selected branch, drop
  completed tasks from next steps, ignore fenced code examples, keep the
  latest status, and report a file as modified only when a matching
  successful tool result exists.
- **Stores and imports:** the permission store is not overwritten when it is
  corrupt, unreadable or from a newer schema; credential migration saves the
  new auth file before removing API keys from settings or archiving legacy
  OAuth files; an SSH remote edit is refused with `PI_SSH_EDIT_CONFLICT`
  when the remote file changed after it was read; imported sessions keep
  interrupted or ambiguous tool exchanges as non-executable history.
- **Compaction:** summaries work with keyless and header-authenticated
  providers and keep the provider's required headers, thinking budgets,
  cache settings and service tier.
- **Bedrock:** credentials are reloaded from the session's own auth file and
  workspace on every request, including for summaries and other auxiliary
  requests.
- **SDK:** `add_workspace_root` and `remove_workspace_root` save the change
  before granting tool access, and a removal takes effect immediately.
- **Classic stack `/mcp add` and `/mcp remove`:** a `.pi/mcp.json` whose top
  level or `mcpServers` member is not an object (an array, a string, a
  number) used to abort pi; it is now refused with `MCP_CONFIG_INVALID` and
  left untouched. `/mcp remove` of a server that is not in the file reports
  `MCP_UNKNOWN_SERVER` instead of claiming success.
- **RPC:** when stdin closes while the session is quarantined after a failed
  save, `pi --mode rpc` exits with the session-persistence error itself
  (`[SESSION_PERSISTENCE_FAILED]` first), not wrapped in a generic message.
- **Startup without extensions:** pi no longer copies the whole model
  registry and credential store twice while starting a session that loads
  no extension. Only extensions can use that copy (it resolves the `model`
  option of `ctx.compact`, new in this release), and it added several
  milliseconds to the start of every print-mode or RPC run.
- **Runtime stack size:** the main runtime's worker threads get a 16 MiB
  stack (it was the runtime default of 2 MiB). A pi built without
  optimization (`cargo build`, `cargo run`) aborted with
  "thread 'asupersync-worker-N' has overflowed its stack" on the first agent
  turn in `--mode rpc`.
- **Sessions:** migrating a JSONL session that contains a row which is not a
  session entry fails with "Bad JSONL entry: ..." again, instead of a bare
  JSON parse error.
- **Extensions:** the `compact` hostcall refuses `options` (or
  `options.model`) that is not an object instead of running a default
  compaction; `AbortSignal.abort()` and `controller.abort()` without a
  reason now produce an `AbortError`, so `error.name === "AbortError"`
  checks work.
- **ACP:** a trusted MCP server whose catalog has failed no longer keeps its
  `mcp_context_<server>` tool in the editor session's tool list.
- **Browser tool:** a click or wheel at an integral point inside nested
  iframes no longer probes the neighbouring pixel, which could refuse the
  action as occluded at a frame edge.
- **Build:** the library compiles again in non-test builds (two errors from
  unbuilt commits), and three integration-test targets compile again
  ([#256](https://github.com/Dicklesworthstone/pi_agent_rust/issues/256)).
- **Performance tooling:** parallel evidence staging no longer fails when
  two runs create the same intermediate directory
  ([#251](https://github.com/Dicklesworthstone/pi_agent_rust/issues/251)),
  and `scripts/perf/render_perf_budgets_md.py` no longer overwrites the
  generated `PERF_BUDGETS.md`.

### Known issues

- **`pi self-update` cannot install this release on Linux x86_64, macOS
  Intel or Windows.** The updater downloads at most 64 MiB, and the
  speed-optimized binaries for those platforms are larger (78, 71 and 74 MB),
  so it stops with "No compatible binary candidate found". Run the installer
  once instead:
  `curl -fsSL https://raw.githubusercontent.com/Dicklesworthstone/pi_agent_rust/main/install.sh | bash`.
  On Apple Silicon and Linux arm64, `pi self-update` works. The limit is
  being raised on `main`; until a release that contains the change is
  installed, updates on those three platforms need the installer
  ([#266](https://github.com/Dicklesworthstone/pi_agent_rust/issues/266)).
- **Long reasoning is drawn slowly on the default stack.** The in-flight
  reasoning block is laid out again on every frame, so frame time grows with
  its length. Since this release every frame is shown (see **Fixed**), but
  with several thousand lines of reasoning in one block the display falls
  behind the stream. The root cause of the old freeze, a terminal library
  that does not present a late frame, is reported upstream
  ([frankentui#104](https://github.com/Dicklesworthstone/frankentui/issues/104));
  pi works around it.
- **Performance claims remain unauthorized.** The retained
  performance-budget evidence is older than its 168-hour freshness window
  ([#252](https://github.com/Dicklesworthstone/pi_agent_rust/issues/252)), so
  `performance_budgets_report_has_exact_v2_contract`
  (`tests/release_evidence_gate.rs`) fails and the full test suite is not
  reported green.
- **The size-budgeted `release` build is over its size budget.** Built with
  `cargo build --release` on Linux x86_64, pi is 52.1 MiB against a 48 MiB
  budget (v0.7.1 was 49.9 MiB), so `binary_size_check`
  (`tests/perf_regression.rs`) fails wherever a release-profile binary has
  been built. Published binaries use the `dist` profile, which that check
  does not measure.
- **Opt-in SQLite session storage** still cannot open an existing WAL/SHM
  pair whose auxiliary files are readable but not writable
  ([#250](https://github.com/Dicklesworthstone/pi_agent_rust/issues/250)).
- **Windows command containment** relies on an unstable standard-library
  feature and is not yet qualified against the stable library contract
  ([#257](https://github.com/Dicklesworthstone/pi_agent_rust/issues/257));
  the optional `wasm-host` feature stays on wasmtime 47
  ([#258](https://github.com/Dicklesworthstone/pi_agent_rust/issues/258)).

## [v0.7.1] — 2026-10-02 — Release

The first release of the 0.7 line. v0.7.0 was tagged but could not be built
by the strict release builder: two vendored test-fixture documents had `&` in
their names, which its source archive refuses, and release tags cannot be
moved. v0.7.1 renames those two files and completes the release recipe: it
preserves the raw binaries and aggregate checksums required by `pi update`,
alongside installer archives, and pins the public key used to verify release
signatures. Everything below is new since v0.6.1.

A minor release because two library structs that `docs/sdk.md` marks Stable
gained public fields (see **Changed**). The CLI's flags and settings stay
compatible, and session files are compatible in both directions.

### Changed

- **Breaking (library API): new public fields.** `pi::sdk::SessionOptions`
  gained `skills_prompt`, `no_context_files` and `advisor`, and
  `pi::sdk::StreamOptions` gained `service_tier`. Code that builds either
  struct by listing every field must add them; code that ends the literal
  with `..Default::default()` (as every example in `docs/sdk.md` does) is
  unaffected.
- **SDK retry and failover.** `prompt()` and `continue_turn()` now apply the
  configured retry policy, and `FailoverStart.attempt` counts from 1. When a
  model-selection or failover switch cannot be saved durably, later prompts on
  that SDK handle return an error until a new or resumed session replaces it
  (a failed turn save during an image-prompt retry is not fenced yet; see
  **Known issues**). A prompt or
  continuation started with an already-aborted signal
  (`prompt_with_abort`, `continue_turn_with_abort`) now returns
  `Err(Error::Aborted)` before any provider or session work, instead of an
  `Ok` message whose `stop_reason` is `Aborted`.
- **Extension provider streams must finish explicitly.** A `streamSimple`
  iterator that yields nothing, or a structured event stream that ends without
  a `done` or `error` terminal, now fails with `PI_EXTENSION_STREAM_INCOMPLETE`
  instead of completing as an empty or partial reply, and an `error` terminal
  must carry `reason: "error"` (or `"aborted"`) matching its message.
- **Secret screening covers the whole provider request.** In the default
  `obfuscate` mode, tool-call arguments, tool schemas, structured tool-result
  details and custom messages are screened alongside text, in one
  transaction: a refused request leaves the session's vault untouched.
  Assistant content that a provider signed (Anthropic thinking signatures,
  Gemini thought signatures, and the `fc_`/`msg_` item ids OpenAI Responses
  replays by) is still screened but sent exactly as the provider produced it,
  so a replay can never be invalidated. `secrets.mode=block` still refuses
  any detection anywhere, including signed content and tool names. Tool
  names are never rewritten.
- **Detector ruleset v5.** OpenAI and Anthropic `sk-` keys are no longer
  matched directly after a letter, so identifiers such as
  `task-management-service` or an MCP tool `mcp__task-master-ai__get_tasks`
  are not treated as credentials. Keys after `=`, `:`, quotes, spaces, `_`,
  digits or percent-encoding are still found.
- **Background-job logs.** The oldest unlocked job logs are now pruned by
  default. `PI_JOBS_ARTIFACT_RETENTION=preserve` keeps the previous behavior.
- **ACP editor sessions** get pi's default tool set, real system prompt,
  skills and context files. Every tool call still asks the editor for
  permission, so expect more permission prompts than before.
- **Dependencies.** `dirs` 7, `similar` 3, `jsonschema` 0.58, `ast-grep` 0.45,
  `vergen-gix` 10 and `enable-ansi-support` 0.3, plus a refresh of every
  semver-compatible dependency. `rquickjs` stays on 0.12: 0.13 made its
  typed-array byte accessors `unsafe`, and this crate forbids unsafe code.

### Added

- **Default (FTUI) stack commands, following OMP:** `/pin` keeps a session at
  the top of `/resume`; `/delete` removes this session (to the trash when one
  is available, with its SQLite and v2 sidecars) and starts a new one;
  `/branch` and Esc Esc rewind to an earlier message; `/restart` relaunches
  pi into the same session; `/dump` copies the session as text and writes the
  request JSON; `/copy` picks a reply or code block (`/copy code|cmd|link`);
  `/fast` toggles priority processing; `/model` and `/switch` take selectors
  with an optional `:level` (by name, such as `opus:high`); `/queue` queues a
  follow-up; `/template`, `/templates`, `/ssh`, `/security`, `/plugins`,
  `/open`, `/reload-plugins` and `/scoped-models`; `@file` attachments and
  image paste; typing filters the `/model`, `/resume` and `/theme` pickers
  (#244).
- **SOCKS5 and SOCKS5h proxies** for provider traffic, with optional
  username/password authentication. There is no automatic loopback bypass:
  list `localhost` and `127.0.0.1` in `NO_PROXY` to keep local model servers
  direct.
- **MCP:** bounded list and map resource URI templates, and composite
  resource arguments in the agent's context tools.
- **web_search:** an optional You.com rung, enabled by `YDC_API_KEY` (#246).
- **Browser tool:** frame discovery, inspection scoped to an embedded
  document, and native form input inside iframes.
- **LSP:** bounded numeric snippet transforms in semantic completions.
- **Agent:** explicit manual queue dispatch control.

### Fixed

- **Windows and WSL** (#182, #242): the bash tool finds a bash when
  `shell_path` is unset, skipping empty and relative `PATH` entries, and says
  once when it falls back to WSL's `bash.exe`; `!command` on the default stack
  honors `shell_path` and `shell_command_prefix`; `pi doctor` reports the
  shell the bash tool will actually run; under WSL, `/copy` and `/share` copy
  through `clip.exe` (UTF-16LE), and ctrl+v pastes clipboard images through
  PowerShell.
- **Default stack:** `--no-context-files` (#216), `--plan-mode`, and `-e`
  extensions under `--no-extensions` are honored; the model is told which
  skills exist; `steeringMode`, `followUpMode` and `hideThinkingBlock` are
  honored and thinking streams live; `/model` shows display names (#214);
  `/resume` re-reads the session list each time; `@file` references in
  messages sent while the agent works are read.
- **ACP:** `session/list` and model/thinking `configOptions` follow the spec
  (#245); editor sessions get the real system prompt and skills list.
- **Providers and streams:** a truncated extension stream can no longer
  authorize a tool call; streamed block completions are validated; SSE
  metadata is bounded and coalesced streams decode on demand; auxiliary
  requests (advisor, `/btw`) are bound to the owner's cancellation and
  deadline.
- **Privacy of auxiliary requests:** the advisor and `/btw` screen their
  complete inputs before truncation, and only accept complete, bounded
  responses.
- **Extensions:** the native runtime shuts down irreversibly and isolates
  its streams across reload, reset and cancellation.
- **LSP:** request cancellation and writes to the server's pipe no longer
  block.

### Known issues

Three tests of features added in this release do not pass yet. They are not
regressions of anything v0.6.1 shipped:

- `sdk_mml_img_failed_retry_save_fences_later_image_prompts`
  (`tests/sdk_multimodal.rs`): when the retry attempt of an image prompt cannot
  save the session, the next prompt on the same SDK handle is not refused.
  Callers that see a session-persistence error should start a new or resumed
  session before prompting again (bead
  `bd-sdk-image-retry-durable-save-fence-5a2b1`).
- `sdk::tests::recovery::recovery_events_reach_subscribers_without_double_firing_typed_hooks`:
  the typed `on_stream_event` hook does not receive the provider's terminal
  `Done`/`Error` events (as in v0.6.1); session subscribers do see the turn's
  outcome (bead `bd-sdk-stream-hook-terminal-events-494a4`).
- `lsp::client::request::tests::dropping_a_posted_request_cancels_it_before_the_next_dispatch`:
  an LSP request dropped before the outbound writer sends it is neither sent
  nor cancelled, rather than sent and then cancelled (bead
  `bd-lsp-cancel-ordering-nonblocking-queue-pr0qa`).

Qualification also exposed two pre-existing limitations: opt-in SQLite
session storage cannot read an existing WAL/SHM pair whose auxiliary files
are readable but not writable
([#250](https://github.com/Dicklesworthstone/pi_agent_rust/issues/250));
parallel performance fixtures can race while creating a shared intermediate
evidence directory
([#251](https://github.com/Dicklesworthstone/pi_agent_rust/issues/251)).
These failed checks remain open; the full test suite is not reported green.
The retained performance-budget evidence has also exceeded its 168-hour
freshness window
([#252](https://github.com/Dicklesworthstone/pi_agent_rust/issues/252));
performance claims remain unauthorized until fresh measurements qualify.

Published installer qualification found a pre-existing latest-version parser
bug: compact GitHub release JSON can make the installer select the release
body instead of `tag_name`
([#253](https://github.com/Dicklesworthstone/pi_agent_rust/issues/253)).
The default installer and ACFS's `--yes --easy-mode` entrypoint failed this
check; explicit-version installation and native self-update passed on Linux
x86_64. Use
`--version v0.7.1` until the installer fix and its ACFS checksum update land.

Also tracked as beads: in a bash child, an authenticated SOCKS proxy is exported
without credentials (`curl`/`git` then fail to authenticate); extension
providers that end a turn with `stop` while returning tool calls are
rejected; on the default stack a built-in command such as `/plan` or
`/status` takes precedence over an extension command of the same name; a
full LSP request queue restarts the language server; a bare `/advisor` on
the classic stack toggles instead of showing status.

## [v0.7.0] — 2026-10-01 — Tag-only

Tagged at `1e4548aa7` with the changes listed under v0.7.1, but never released:
see the note at the top of v0.7.1. There are no v0.7.0 binaries or crate.

## [v0.6.1] — 2026-09-24 — Release

### Fixed

- **`pi self-update` works again.** It failed on every published release with
  `SHA256SUMS download failed with HTTP status 302`, because GitHub serves
  release assets through a redirect to a signed download host and the updater
  did not follow redirects. `SHA256SUMS`, the binary and the release lookup
  now follow up to five redirects. A redirect from `https` to plain `http`,
  to any other scheme, or without a host is refused. Checksum verification is
  unchanged. Because the bug is in the updater that is already installed,
  getting to v0.6.1 still needs the install script or a manual download.
  Later updates can use `pi self-update`.

## [v0.6.0] — 2026-09-24 — Release

The Windows fixes below are why this release exists: **v0.5.0 and v0.5.1 are
unusable on Windows**, because every message fails with `Access is denied.
(os error 5)` when the session is saved. Anyone on Windows should update.

It is a minor rather than a patch release because it also carries everything
merged since v0.5.1 (about 680 commits), including one breaking change to the
library API (see **Changed**). The CLI's flags and settings stay compatible.

Linux release binaries are now built against a glibc 2.28 floor. The v0.5.1
Linux binaries needed glibc 2.43, so they would not start on Ubuntu 24.04,
Debian 12, RHEL 9 or anything else older than Ubuntu 26.04.

### Changed

- **Breaking (library API): MCP discovery and bootstrap need an explicit
  project-trust decision.** `pi::mcp::config::discover` and
  `pi::mcp::McpManager::bootstrap` now take a trailing `project_trusted: bool`.
  The old three-argument forms assumed the project was trusted, so omitting
  the argument read the project's MCP configuration. The
  `*_with_project_trust` variants are gone because the canonical functions now
  do what they did. CLI users are unaffected.

### Fixed

- **Every message failed on Windows with `IO error: Access is denied. (os
  error 5)`** (#239, regression since v0.5.0). Saving a session bumps the
  session-index generation counter, which was opened append-only and then
  locked; Windows `LockFileEx` refuses an append-only handle. The counter is
  now opened read + append, so the first save of a session succeeds.

- **The TUI acted on key releases on Windows** (#239). Windows consoles
  report a Release for every key; the FTUI stack treated it as a second
  press, so menus moved two rows per keystroke and `/model` + Enter picked the
  first model instead of opening the picker. Releases are now ignored;
  auto-repeat still counts.

- **Tool paths written as `~\...` were not expanded on Windows.** Only `~/`
  was treated as the home directory, so `read ~\notes\todo.txt` looked for a
  directory literally named `~` under the working directory. On Windows `~\`
  now expands like `~/`; on Unix `~\x` stays a literal file name.

- **The unit-test suite builds for Windows again.** A misplaced `#[cfg(unix)]`
  left a Unix-only MCP test compiled everywhere, so `cargo test --lib` did not
  build for `x86_64-pc-windows-msvc`.

- **Provider streaming fails closed instead of guessing.** Anthropic, Bedrock,
  Azure, OpenAI and the shared SSE decoder check that a streamed tool call is
  complete and well-formed before it can run. Oversized frames, corrupt UTF-8
  and silently dropped frames are now errors; before, some of them were
  truncated or skipped. Stalled keepalive-only streams yield and can be
  cancelled.

- **Print mode honours `--session`, `--session-dir`, `--continue` and
  `--resume`.** `--session` pointing at a missing file creates it instead of
  failing, and `--continue` works on the default TUI.

- **Extension filesystem writes are staged and published atomically.** They
  keep Linux ACLs and xattrs, and can no longer escape their scope through
  create paths or unlink races. An ancestor `package.json` grants authority
  only if it declares the entry.

- **Failover and retry share one implementation across print mode, RPC and
  the default TUI.** The primary model comes back after a cooldown on every
  surface, fallback chains are deduplicated by model identity, and failover
  provenance survives reopening a session.

- **A closed stdout pipe is no longer reported as a crash**, on any surface.

- **The default TUI no longer hides or mislabels commands.** `/help` lists
  every command the stack runs, real commands are no longer reported as
  "Unknown command", `keybindings.json` is read, and `/hotkeys` shows only
  bindings that do something.

- **HTTP proxy credentials are kept out of logs and errors**, and proxy
  authorities are validated.

### Added

- **Default TUI:** `/copy`, `/changelog`, `/export`, `/share`, `/hotkeys` and
  `/tan`; shift+tab cycles the thinking level, ctrl+l opens the model picker,
  f1 shows help, ctrl+u deletes to line start; transient provider failures are
  retried; the session picker can sort and browse named sessions; extension UI
  requests are answered in the TUI.
- **Providers:** Gemini thinking controls, signed reasoning state and Files API
  staging for reusable media (#225); Bedrock ConverseStream with reasoning and
  prompt caching; Claude on Vertex AI; Cohere multimodal input, reasoning and
  indexed streaming; Copilot recovers rejected session tokens without
  replaying the stream.
- **LSP tools:** completion with auto-imports, signature help, inferred-type and
  parameter hints, call and type hierarchies, pull diagnostics and workspace
  diagnostic scans, document and range formatting, and code actions and
  refactors (renames, file moves with import updates) that are previewed and
  approved before anything is applied.
- **MCP:** resources and resource templates, prompts, argument completion,
  paginated tool catalogs with live refresh, tool-argument and
  structured-output validation, audience annotations on tool results, and
  owner-scoped cancellation and deadlines.
- **Browser, desktop and media tools** now do the real work that was
  previously simulated: native Chromium/CDP sessions with accessibility
  snapshots, input, dialogs, uploads and bounded downloads; X11 input and
  AT-SPI inspection; and OpenAI, Gemini and xAI image generation, editing,
  vision and speech. All outputs stay inside the workspace.
- **Debugger (DAP):** Delve for Go, thread-specific stops, exception
  inspection, and editing variables while stopped.
- **Plan mode:** proposals are bound to a branch and persisted. Execution is
  limited to explicit file scopes, and a recovered session needs fresh
  approval.
- **Sub-agents and memory:** verified child completion, isolated
  snapshots of dirty workspaces, a shared delegation budget and deadlines;
  durable session-shared memory keys with revision-checked writes, atomic
  transactions and authenticated reflection.
- **SDK:** live steering, follow-up and abort within a turn; turn-wide
  deadlines; a shared retry policy; failover on the SDK path; a concurrent
  write-only RPC control lane; and live event streaming from an RPC
  subprocess.
- **Sessions:** resume history is searchable and paged; SQLite sessions page
  history reads, stream writes and deduplicate media.
- **Config:** misspelled settings keys are reported, including keys inside
  nested objects. `PI_SKIP_VERSION_CHECK` is honoured.
- **Import:** Claude and Codex conversations keep their complete tool
  exchanges and can be resumed safely.
- **Security:** a locked-dependency inventory for Cargo and npm, and an OSV
  audit that writes SARIF.

## [v0.5.1] — 2026-09-12 — Release

Windows-only. Nothing on Linux or macOS behaves differently; the binaries for
those platforms are rebuilt from this commit and are otherwise unchanged.

v0.5.0 got `pi_agent_rust` compiling for `x86_64-pc-windows-msvc` again after
it had been broken since some point after v0.3.0, but it only ever built the
lib and bin targets there. Running what the Unix gate runs — `cargo check
--all-targets` and `cargo clippy --all-targets -- -D warnings` — found the
target still broken past that point, across nine rounds as each fix let
compilation reach further. Windows now passes exactly the gate Unix does.

### Fixed

- **The `--list-models` cache fingerprint could accept a swapped file on
  Windows.** `same_file_identity` returned `true` unconditionally off Unix, so
  both of the fingerprint's TOCTOU identity checks — open handle against
  pre-open path, and again against the path after the read — were no-ops
  there. Only size and mtime still had to agree, which a same-size edit inside
  one filesystem timestamp tick satisfies. It now uses the
  `file_identity::FileIdentity` introduced in v0.5.0, giving Windows the same
  volume-serial-plus-file-index comparison Unix gets from `(dev, ino)`.

- **Fingerprinted files were opened through reparse points on Windows.** The
  Unix arm opens with `O_NOFOLLOW`; the Windows arm used a plain
  `File::open`, so a junction or symlink at the path was traversed and the
  fingerprint described whatever it pointed at. It now passes
  `FILE_FLAG_OPEN_REPARSE_POINT`.

- **A `HOMEPATH` without a leading separator produced a drive-relative home
  directory on Windows.** With `HOMEDRIVE=C:` and `HOMEPATH=Users\me`, the
  fallback joined them with `PathBuf::push`, which deliberately suppresses the
  separator after a bare drive prefix — leaving `C:Users\me`, a path resolved
  against the current directory on C: rather than its root. pi would then read
  and write `auth.json`, settings and sessions somewhere under the working
  directory. All three copies of the join (`auth`'s general and AWS lookups,
  and the Anthropic provider's) now write the separator explicitly. Running
  the unit suite on Windows for the first time is what surfaced this: on Unix
  the same `push` inserts `/`, so the test covering it had always passed.

- **`tests/e2e_cli.rs` did not compile on Windows**: `Arc` was imported under
  `cfg(unix)` but used from an ungated helper, and `running_as_root` was
  defined only for Unix while one caller was ungated.

### Changed

- Windows-only lint hygiene, none of it user-visible: roughly twenty
  `cfg(not(unix))` no-op stubs that must keep their Unix arm's fallible
  signature now carry the matching `allow`s, and imports, constants and one
  struct field reachable only from Unix-gated tests are gated to match.
  Several genuinely reducible spots were rewritten rather than suppressed —
  `is_executable`, `is_already_exists`, `is_executable_file`, the `\\?\`
  prefix stripper's nested `if`s and format arguments, `path_for_line_output`'s
  needless `return`, and `win_job`'s redundant `pub(crate)`.

### Known

- The Windows unit suite (`cargo test --lib`) ran for the first time in this
  release: **8205 of 8261 pass**. The 56 failures are POSIX-shaped test
  harnesses rather than product defects — cases that spawn `sh`, assert Unix
  lock and signal semantics (`SIGTSTP`, `SIGTERM` reaping, stale-lock healing),
  or expect Unix path encodings. They are tracked rather than fixed here; the
  one failure that did turn out to be a product defect is the `HOMEPATH` fix
  above. Integration tests (`tests/`) have still never been run on Windows.

- `e2e_cli_startup_surfaces_configured_resource_failures` still carries a
  `running_as_root` skip guard copied from the auth-permission tests, though
  it has no auth fixture and no permission premise. The guard makes the test
  skip on root gate workers, where it would otherwise fail. Making it compile
  on Windows did not touch that; removing the guard belongs with fixing what
  it hides.

## [v0.5.0] — 2026-09-11 — Release

> Cut from `main` with `v0.4.0` left as Tag-only: that tag (2026-09-01,
> `5bd3e353`) never got a GitHub Release and sits 192 commits behind this one,
> so publishing it now would ship none of the work below. Everything since
> v0.3.0 is in this release.

### Fixed

- **Windows builds again.** The crate had stopped compiling for
  `x86_64-pc-windows-msvc` somewhere after v0.3.0 — ten hard errors, so
  `cargo install pi_agent_rust` failed outright on Windows and no release
  binary could be produced. Nothing caught it because this repository runs no
  CI and the quality gate builds only the host target. Three independent
  causes: the crash reporter's fatal-signal watcher referenced
  `signal_hook::iterator` and `SIGBUS`, neither of which exists off Unix, and
  is now Unix-only (Windows abnormal exits that Rust can see arrive as panics,
  which the panic hook already captures); and the Windows file-identity checks
  in `jobs` and `mcp::trust` read `volume_serial_number`/`file_index` off
  `std::os::windows::fs::MetadataExt`, which are still behind the unstable
  `windows_by_handle` feature and so unavailable to a crate that must also
  build on stable. Both now go through a new `file_identity::FileIdentity`
  that reads the same two values from an open handle via `winapi-util`, so the
  identity comparisons keep their exact TOCTOU semantics on both platforms
  rather than being weakened to make the build pass.

- **Extensions receive `message_*` and `tool_execution_*` on the default
  interactive stack again** (bd-82331). `AgentEvent`s reach extensions by two
  routes: four lifecycle events are dispatched from inside the agent loop, and
  the six observation events reach them only if the surface routes its own
  event stream through an `EventCoalescer`. Print, RPC and `--classic` each
  did; the SDK path did not, and since v0.4.0 the default interactive stack
  IS the SDK path. An extension that observed streaming output or tool
  execution loaded, ran its lifecycle hooks, looked installed, and silently
  did nothing — with no error, because the events were never routed rather
  than dropped. Extensions that *modify* behaviour (`tool_call`,
  `tool_result`, `context`, …) were never affected.

- **`/new` and `/resume` no longer silently stop extension observation**
  (bd-82331). Both build a replacement session from the launch template, which
  cannot carry a runtime handle, so the fix above worked until the first
  `/new` — after which observation stopped again for the rest of the session.

- **Print mode returns to the primary model after a failover cooldown**
  (bd-gm481.1). A `--message` sequence that failed over ran every later prompt
  on the temporary fallback with no way back: nothing recorded what the
  primary had been, the chain cursor reset each prompt so the walk could
  reinstall the fallback it was already on, and no cooldown was ever started.
  RPC has had this since v0.2.0; print now matches it.

- **`maxFailoversPerTurn` counts successful swaps, not scan attempts**
  (bd-oqo03, bd-oqo03.1). Malformed, uncredentialed, unconstructible, current
  and duplicate chain entries consumed the per-turn budget and could hide a
  later valid fallback; a prior turn's cursor sitting at the cap could block
  every failover in a new turn.

### Changed

- **`failover_start.attempt` is now the successful-swap ordinal, and the chain
  position moved to a new `chainIndex` field** (bd-oqo03). `attempt` used to
  carry the chain cursor *after* it advanced, so the entry at chain index 0
  reported `attempt: 1` and looked like a correct ordinal by coincidence.
  Consumers reading `attempt` to mean "which swap is this" were right by
  accident and are now right on purpose; consumers reading it as a chain
  position should move to `chainIndex`.

- **Extension events are logged on both dispatch routes.** `ext.event.start`
  was emitted for coalescable events only, so whether an event appeared in the
  log depended on an internal detail invisible from outside. Batched events
  now log identically, with `batched=true`.

## Carried forward from the unpublished v0.4.0 cycle

Everything below landed after v0.3.0 and has never appeared in a published
release. It is listed separately from the entries above only so each group
reads as one Added/Changed/Fixed set; all of it ships in v0.5.0.

### Added

- **Machine-readable fatal-error record in `--mode json` / `--mode rpc`**
  (gh [#217](https://github.com/Dicklesworthstone/pi_agent_rust/issues/217)):
  a startup failure (config, credentials, state directory, usage) used to
  exit non-zero with only stderr prose. Both modes now print exactly one
  `{"type":"error","phase":"startup","code":"<stable code>","message":"…","exit_code":N}`
  line on stdout first (`phase: "run"` if the stream had already opened).
  `code` reuses the auth diagnostic codes (`auth.missing_api_key`, …) and
  otherwise names the error family; text mode is unchanged.

- **OpenRouter reasoning forwarding** (gh
  [#220](https://github.com/Dicklesworthstone/pi_agent_rust/issues/220)):
  `compat.thinkingFormat: "openrouter"` maps pi's thinking level onto the
  gateway's normalized `reasoning: {"effort": …}` object (or
  `{"max_tokens": …}` when the model's `thinkingLevelMap` maps a level to
  an integer budget; `{"off": "none"}` forces thinking off). It is the
  default for reasoning models on the `openrouter` provider or any
  `openrouter.ai` base URL, so `--thinking high` now reaches the model
  instead of being dropped; non-reasoning models send no `reasoning` key,
  and vendor dialects (`thinking`/`reasoning_effort`) are never sent
  through the gateway. `xhigh`/`max` are no longer clamped for those
  models, and `compat.openRouterRouting` keys (including a `reasoning` or
  `store` of your own) still merge on top.

- **Inline video and audio input for Gemini-family models** (gh
  [#212](https://github.com/Dicklesworthstone/pi_agent_rust/issues/212)):
  a `media` content block (`{"type":"media","data":…,"mimeType":…,"name":…}`),
  `InputType::Video`/`Audio` (`input: ["video", "audio"]` in `models.json`
  and extension model registration; unknown labels now warn instead of
  vanishing), and a settings-gated `read_media` tool
  (`media.enableReadMedia`, or `--tools read_media`) that attaches a local
  mp4/webm/mov/mp3/wav/m4a/ogg/flac file. Gemini, Gemini CLI, and Vertex
  Gemini models receive the block natively as an `inline_data` part and
  declare `video`/`audio` in their bundled catalog entries; every other
  provider degrades it to `[media omitted: <name>, <mime>, <size>]` and the
  payload never leaves the machine. One file is capped at 5 MiB
  (`media.maxBytes`) because the block is base64-inlined into the session;
  blob sidecar storage for larger inputs is tracked in
  [#225](https://github.com/Dicklesworthstone/pi_agent_rust/issues/225).
  Gemini tool results that carry images or media now attach them on a
  trailing user turn instead of dropping them as `[Image (…) omitted]`.

- **`--no-context-files`** (gh
  [#216](https://github.com/Dicklesworthstone/pi_agent_rust/issues/216)):
  disables `AGENTS.md`/`CLAUDE.md` discovery (global agent dir, cwd, and
  every ancestor) and the foreign-format workspace-rules import, so a host
  that composes the whole system prompt gets exactly that prompt. Also
  `PI_NO_CONTEXT_FILES=1`. `--no-skills` remains a separate switch.

- **`providers.<id>.modelOverrides` in `models.json`** (gh
  [#220](https://github.com/Dicklesworthstone/pi_agent_rust/issues/220)):
  per-model patches with upstream pi's spelling. A known catalog id is
  patched in place; an unknown id under a bundled provider is added from the
  provider's ad-hoc defaults, so `compat.openRouterRouting` (and
  `maxTokens`, `cost`, …) can be pinned for a gateway model such as
  `openrouter/deepseek/deepseek-v4-pro` without redefining the provider.

- **`current_time` tool** (gh
  [#207](https://github.com/Dicklesworthstone/pi_agent_rust/issues/207),
  [#103](https://github.com/Dicklesworthstone/pi_agent_rust/issues/103)):
  a read-only built-in that returns the host's wall-clock time as UTC and
  local ISO-8601 timestamps, the UTC offset, Unix epoch seconds, weekday, and
  ISO week (the local zone follows `TZ`); it takes no arguments and its
  details carry stable camelCase keys. The system prompt keeps carrying only
  the date so the cached prefix stays stable within a day, and now tells the
  model to call `current_time` for anything time-of-day dependent. Essential
  tier and in the default `--tools` list.

- **Portable DSR quality recipe**: `.dsr/repos.yaml` carries the registered
  `pi_agent_rust` quality checks so any host can run
  `DSR_REPOS_FILE=.dsr/repos.yaml dsr quality --tool pi_agent_rust` (or
  merge the entry into `~/.config/dsr/repos.yaml`) instead of depending on
  one machine's registry.

### Changed

- **Print mode fails loudly when tool calls were denied for want of an
  approval surface** (gh
  [#224](https://github.com/Dicklesworthstone/pi_agent_rust/issues/224)):
  the approval mode defaults to `always-ask` on every surface, and print mode
  cannot prompt, so a default `-p` run had every gated tool call denied while
  the process still exited 0 with a normal stop reason. A caller reading the
  exit code, or the final `stop_reason`, saw a successful run that had
  silently lost all tool use. Such a run now ends with exit code **3**, a
  stderr explanation naming `--approval-mode yolo` as the fix, and — in
  `--mode json` / `--mode rpc` — the usual single fatal-error record with
  `"code": "approval.surface_unavailable"`. The stream is flushed first, so a
  JSON host still receives the whole transcript before the failure.

  **This is a breaking change for `--mode json` callers** that relied on exit
  0 regardless of outcome. The default itself is deliberately unchanged: the
  absence of a TTY is not consent, and auto-approving to match the Node CLI
  would silently grant `bash` and write access to any script that never opted
  in. An ordinary user denial is unaffected and still exits 0.

- **Extension hostcalls share the agent's tool registry**: the JS, native,
  and WASM extension runtimes used to be handed their own plain copy of the
  tool registry at pre-warm, so a `pi.tool` hostcall could not see tools
  mounted later (extension-registered tools, MCP tools, the plan tools) and,
  on the SDK and FrankenTUI paths, ran without the session's workspace
  confinement. One shared registry (`SharedToolRegistry`, snapshot-swap; no
  lock is held across a tool's execution) now backs the agent and every
  extension host: mounts publish a new snapshot, and each hostcall resolves
  against the current one under the same undo recorder and workspace roots
  as the agent's own tool calls. `Agent::with_shared_tools` and
  `Agent::shared_tools` expose the handle; `Agent::new` keeps working.
  `pi.setActiveTools` now applies to the live registry in the same published
  swap: extension tools left out of the list are shelved (unreachable for
  the agent's next provider schema and for execution) and come back when
  named again; built-in and MCP tools are untouched. Previously the call only
  updated extension-manager metadata consulted when wrappers were collected,
  so an already-mounted tool stayed callable.

- **MCP servers registered by extensions after startup reach the live
  session**: startup copied extension-registered MCP definitions into the
  session's MCP manager once, so a `registerMcpServer` call from a later
  extension callback only updated the extension manager's snapshot and stayed
  unreachable until restart. SDK and FrankenTUI sessions now sync at the
  start of every prompt (`sync_extension_mcp_registrations`), the classic
  TUI runs the same sync at the start of each turn, and the RPC loop runs it
  on the first attempt of every prompt (the session it owns now carries the
  MCP manager, `AgentSession::set_mcp_manager`): definitions the MCP manager
  does not know yet are registered under the same trust gate as at startup,
  trusted servers are connected, and only tool names not already mounted are
  added.

- **Docs now describe the shipped TUI**: README, AGENTS.md, and `docs/tui.md`
  document FrankenTUI as the default interactive stack with `--inline` and
  `--classic`, list the settings-gated `browser`, `computer`,
  `inspect_image`, `generate_image`, and `tts` tools, and retire the FAQ
  line that called web browsing and image generation out of scope.

- **DSR quality recipe runs every test binary**: the `cargo test` check now
  passes `--no-fail-fast`, so the integration and conformance binaries execute
  and report in the same run even when an earlier binary is red (the check
  still fails on any failure).

- **DSR test check runs against the worker's `/tmp`**: the recipe prefixes
  the test command with `env TMPDIR=/tmp` because the project-local temp
  directory rch exports can be owned by another uid on a worker, which pi's
  strict mode-class checks refuse.

- **Drop-in slash-command parity tests are ignored in the gate**: the three
  `tests/dropin_slash_differential.rs` tests that need the legacy pi-mono
  tsx runner (a git-ignored `node_modules` tree that never reaches the DSR
  workers) are marked `#[ignore]` with that reason. They report as ignored,
  never as passed, and still run with `-- --ignored` on a host that
  provisioned pi-mono; the strict drop-in program itself is retired.

- **JSON-mode extension UI events use camelCase**: the `extension_ui_request`
  envelope's `capability_prompt` flag is now `capabilityPrompt`, matching
  the rest of the JSON-mode contract.

- **Performance-evidence validators accept `git_commit`**: the Rust
  validators in the release-readiness, release-evidence and semantic
  workspace graph checks treat the perf harness's `git_commit` provenance
  field as optional, like the README evidence checker already did.

- **README evidence checker is exercised by the gate**: its `--self-test`
  now validates against its own fixture inventory instead of borrowing the
  live performance artifact (it had been failing silently since the
  2026-08-28 evidence refresh), and `tests/readme_evidence_checker.rs` runs
  the self-test plus the live README verdict under `cargo test`. The live
  check still fails closed on the current performance summary.

### Fixed

- **`ftui` clipped long answer lines instead of wrapping them** (gh
  [#227](https://github.com/Dicklesworthstone/pi_agent_rust/issues/227)):
  the conversation body is one `Paragraph`, and ftui's paragraph defaults to
  `WrapMode::None`, which stops drawing each line at the right edge of the
  region. Any answer line longer than the terminal was truncated mid-word
  with no indication, and the markdown renderer could not compensate because
  it takes no text width. The body is now wrapped in `conversation_text`
  (word wrap with a grapheme fallback, so unbroken URLs hard-break and
  wide characters are measured in cells), with a hanging indent that keeps
  wrapped list items and fenced code in their column. Two width bugs fell
  out of it: the table budget and the render cache read `self.term`, which
  the first frame has not yet received a resize for, and the tail-follow
  scroll went through a `u16` offset that saturates past 65535 rows — both
  now use the frame's own body width, and the body is sliced to the visible
  window. The bubbletea stack was never affected; it wraps explicitly.

- **`read` returned empty content for every file on Windows** (gh
  [#182](https://github.com/Dicklesworthstone/pi_agent_rust/issues/182)):
  `ReadTool` opens a file once and clones the handle to fingerprint it for
  the tool-output cache, but `File::try_clone` shares the OS file position.
  The fingerprint read through `positioned_file_read`, which is cursor-neutral
  on Unix (`read_at`) and *not* on Windows (`seek_read` leaves the cursor at
  the end of the read) or in the portable fallback (it seeks a shared clone).
  The real read therefore started at EOF, returned zero bytes, and the empty
  file branch answered with empty content and `is_error: false` — a silent
  wrong answer for any file up to the 2 MiB fingerprint limit. `grep` was
  unaffected because it fingerprints through its own handle. The primitive
  now restores the position it found on every platform, which fixes the same
  latent hazard at every other call site, and reports a failed restore rather
  than leaving the cursor at an unknown offset. Invisible on Linux and macOS
  by construction, so it shipped in two releases.

- **`--mode json` stdout is linear in the response length** (gh
  [#222](https://github.com/Dicklesworthstone/pi_agent_rust/issues/222)):
  every `message_update` line carried the whole accumulated assistant
  message twice (`message` and `assistantMessageEvent.partial`), so a
  50 KB reply produced ~500 MB of stdout. `message_update` records are now
  delta-only, matching upstream pi 0.84; `message_start`/`message_end`
  still carry the full message. RPC mode is unchanged.

- **`usage.cost` is populated** (gh
  [#221](https://github.com/Dicklesworthstone/pi_agent_rust/issues/221)):
  nothing ever priced a finished turn, so `usage.cost.*` was `0.0` on every
  provider. Finished assistant messages are now priced from the model's
  catalog rates; OpenRouter requests ask for usage accounting
  (`usage: {include: true}`) and the billed `cost` is kept as the total —
  the only cost source for ad-hoc gateway model ids.

- **`before_provider_request` handlers chain** (gh
  [#219](https://github.com/Dicklesworthstone/pi_agent_rust/issues/219)):
  with several handlers (or several extensions) only the last-registered
  handler's rewrite reached the wire. Handlers now run in load order, each
  sees the previous handler's payload, and in-place mutations of
  `event.payload` are honored.

- **Startup no longer aborts on unrelated OAuth credentials or a read-only
  store** (gh
  [#218](https://github.com/Dicklesworthstone/pi_agent_rust/issues/218),
  [#217](https://github.com/Dicklesworthstone/pi_agent_rust/issues/217)):
  an explicit `--api-key` for an explicit model skips the stored-credential
  refresh entirely; otherwise expiring OAuth credentials are refreshed per
  provider and only a failure for the selected provider is an error. A
  non-writable `~/.pi/agent` is read without a lock instead of failing
  with `auth lock: Permission denied`, and the stale-credential prune can
  no longer fail startup.

- **Secret masking catches API keys that contain dots** (gh
  [#211](https://github.com/Dicklesworthstone/pi_agent_rust/issues/211)):
  the `sk-` rule and the generic `KEY=value` rule rejected `.` inside the
  token, so dotted OpenAI-compatible keys (Alibaba BaiLian `sk-sp-H.EEDDM…`)
  reached the model in plaintext while the same key with the dots replaced
  by digits was vaulted. Ruleset v2 accepts single dots *between* token
  characters only — a key at the end of a sentence no longer swallows the
  period, dots do not count toward the minimum length, and a dotted generic
  value without any digit (`apiKey: process.env.OPENAI_API_KEY`) is left
  alone. Same audit added `gho_`/`ghu_`/`ghs_`/`ghr_` GitHub tokens and a
  signed-JWT rule, and orders `sk-ant-` ahead of `sk-` so the audit label
  names the tightest rule. Rotate any dotted key that was pasted into a
  session on an earlier build.

- **Gemini / Vertex AI no longer report a cut-off stream as a complete
  answer** (gh
  [#213](https://github.com/Dicklesworthstone/pi_agent_rust/issues/213)):
  a transport close before the chunk carrying `finishReason` (proxy reset,
  idle timeout, dropped connection) was emitted as a clean `Done`/`Stop`, so
  the truncated text was committed to the session and the transient-error
  retry never ran. Both providers now surface a retryable `unexpected EOF`
  error like the Anthropic and OpenAI streams already did, and a refused
  prompt (`promptFeedback.blockReason`) becomes a named provider error
  instead of an empty success. The HTTP body-idle timeout that bounds a
  stalled provider stream gained direct tests (stall fires, live-but-slow
  streams reset the bound, transport errors pass through).

- **FTUI launches boot the extension runtime once**: the classic startup
  path no longer pre-warms, enables, and then discards a second extension
  runtime (with a second `startup`/`session_start` hook dispatch) before the
  default FTUI stack creates its own SDK session.

- **Extension `pi.tool` file writes are undoable**: the runtime's hostcall
  registry now shares the session's undo recorder (and, on the classic
  path, its workspace roots), so files written through extension hostcalls
  appear in `/undo` and respect workspace confinement like agent tool calls.

- **RPC quarantine rejections name the state**: a command refused while
  terminal persistence is quarantined now answers with
  `<command> is quarantined after an indeterminate transition: <reason>`,
  matching the other quarantine messages, so clients can recognise the state
  instead of parsing the underlying persistence failure. Closing stdin while
  quarantined still ends the server loop with the surfaced error.

- **MCP HTTP transport survives servers without a GET stream**: the optional
  server-initiated event stream is opened in the background; a server that
  answers that GET with anything but 405 or a `text/event-stream` body used
  to retire the whole transport, so the next request or notification failed
  with "HTTP transport was aborted before request dispatch". Such answers now
  mean "no server stream" and are logged, while requests keep flowing.

- **Failover lifecycle closes on fallback turns**: a turn that swapped to a
  fallback-chain entry emitted `failover_start` but no matching end, so JSON
  and RPC consumers saw the lifecycle stay open through `agent_end`. Print
  JSON mode and the RPC loop now emit exactly one
  `failover_end { restoredPrimary: false }` naming the fallback, whether the
  fallback succeeded, failed, or the turn was aborted or its restoration
  failed: the RPC loop emits it before its deferred terminal `agent_end`;
  print JSON mode emits it with the other lifecycle closers
  (`auto_retry_end`) after the fallback attempt's `agent_end`. Cooldown
  restoration keeps its own `failover_end { restoredPrimary: true }`.

- **Fallback chain walks skip no-op entries and stop spending the cap on
  them**: print mode bounded its chain cursor by `maxFailoversPerTurn`, so a
  malformed, uncredentialed, or unconstructible entry consumed the budget and
  hid a later valid entry; both print and RPC would also install a chain
  entry equal to the live model or a duplicate of an earlier entry, emitting a
  phantom `failover_start` for a swap to itself. The walk is now bounded by
  the chain, skips the current model and duplicate specs, and only a
  successful swap counts against the per-turn cap on both surfaces.

- **Persistence fault-injection runner checks the right test identity**:
  `scripts/e2e/run_persistence_fault_injection.sh` compared each case's
  `result.json` `test_name` (the cargo test function it ran) against the
  harness test id the Rust test stamps on its JSONL diagnostics, so the
  integrity summary failed `result_identity_current` after both cases
  passed. The two identities are now checked separately, and a failed
  summary prints the failing check names and any source-tree movement on
  stdout instead of a bare exit code.

- **Perf orchestrator names its blockers**: when the post-generation evidence
  contract or the final artifact staging blocks a run, the log now lists the
  contract failures, the blocked staging contract ids, and each
  stratification layer's evidence state and node/bun ratios, so a gate
  transcript explains the refusal without the JSON artifacts. The fake
  toolchain fixtures in `tests/bench_schema.rs` were brought back in line
  with the current staging and comparison contracts (semantic_context
  Criterion estimates, the Criterion-produced pijs comparison contract, the
  newer fence ordering and validator wording).

- **Hidden extension messages reach the model**: custom messages injected by
  extensions (for example from `before_agent_start`) with `display: false`
  are sent to the provider like visible ones; `display` only controls TUI
  rendering. pi's own hidden provenance records (the semantic context bundle
  entry) stay out of the provider context because their payload travels in
  the system prompt.

- **A stray `.codex` file no longer blocks startup**: the workspace-trust
  scan treated "Not a directory" on `.codex/config.toml` as a configuration
  error and refused to start pi in any directory containing a regular file
  named `.codex`; a file where a surface directory is expected now counts as
  "no surface", like a missing path.

- **Perf orchestrator no longer aborts on `ROOT_DIR`**:
  `scripts/perf/orchestrate.sh` referenced an undefined `ROOT_DIR` in the
  extension-benchmark validation path (since 2026-08-26), which under
  `set -u` aborted every orchestration that reached it.

- **Installer no longer depends on `SHA256SUMS`**: the network preflight
  probed the aggregate checksum manifest, which DSR releases may not ship at
  all, so canonical releases warned during preflight and the installer touched
  `SHA256SUMS` even when the per-asset `.sha256` sidecar was authoritative. It
  now probes the release page. `tests/installer_regression.sh` is green again
  (69/69; five cases had been failing since 2026-08-06 without any gate
  running them).

- **Verification lane realigned with the newer product contracts** (test and
  evidence changes only, no product behaviour changed): the MCP HTTP transport
  tests now expect the fail-closed retirement rule (a malformed, mismatched,
  or 202-acknowledged request retires the transport; an indeterminate abort
  sends one `notifications/cancelled`); the auto-compaction "stale snapshot"
  test no longer deadlocks against the agent-session lock it was waiting on;
  the `/share` TUI tests trust their own project settings via
  `PI_WORKSPACE_TRUST`; the RPC plan-mode test retries `approve_plan` and
  the follow-up prompt while the RPC loop answers "wait before running"
  (it fired both into the still-streaming turn and then into the post-turn
  compaction handoff, which is the documented client contract) and drains
  the child's output pipes; the FrankenNode matrix check
  ignores the generating host's Node/Bun versions; the extension stress test
  measures RSS growth after a warm-up cycle; the OCO budget tuner gained real
  regret and rollback unit tests; the traceability matrix, e2e scenario
  matrix, and perf SLI contracts cover every classified suite again (incl.
  the background `/tan` workflow); the swarm runpack golden was regenerated
  after review. One user-visible touch: the `/share` success message now
  puts the share URL and the gist link in their own paragraphs so the TUI
  no longer soft-wraps them into the warning sentence.

---

## [v0.4.0] — 2026-09-01 — Tag-only

> Tagged on 2026-09-01 but not yet published: no GitHub Release exists for
> `v0.4.0` as of 2026-09-02 (the latest published release is v0.3.0). The
> heading flips back to "Release" in the commit that publishes it through
> DSR (bd-ghfu4).

### Added

- **System/custom CA certificate support** (gh
  [#186](https://github.com/Dicklesworthstone/pi_agent_rust/issues/186)):
  `PI_HTTP_USE_SYSTEM_CERTS=1` switches the HTTP client from the bundled
  webpki roots to the OS trust store. Setting any of `SSL_CERT_FILE`,
  `SSL_CERT_DIR`, `REQUESTS_CA_BUNDLE`, or `CURL_CA_BUNDLE` implies the same
  opt-in (curl/requests semantics) and merges the referenced CA bundle in —
  needed behind TLS-terminating corporate proxies. Webpki roots stay the
  default: loading the macOS trust store is expensive at startup (gh #101),
  and `PI_HTTP_USE_SYSTEM_CERTS=0` forces webpki even when an ambient
  custom-CA var is present.

- **`prompt_cache_key` on OpenAI-shaped requests** (gh
  [#188](https://github.com/Dicklesworthstone/pi_agent_rust/issues/188)):
  chat-completions, Azure, and Responses requests (codex mode included) now
  carry a cache-affinity key, defaulting to the session id — matching the TS
  `openai-responses` provider. Some stacks (observed: Azure OpenAI behind a
  LiteLLM proxy) give streamed requests no prompt-cache affinity at all
  without it. `PI_PROMPT_CACHE_KEY` overrides the key (`off`/`none` disables
  it), and `PI_CACHE_RETENTION=none` suppresses it entirely (TS parity).
  When the key is disabled/suppressed the field is omitted altogether, so
  backends that reject unknown params can be restored to the previous wire
  format with `PI_PROMPT_CACHE_KEY=off`.

- **`PI_COPILOT_GITHUB_API_BASE`**: moves the GitHub Copilot OAuth token
  exchange to a GitHub Enterprise / data-residency REST API host (e.g.
  `https://github.example.com/api/v3`). Complements the gh #191 fix below,
  which stops the catalog `base_url` from steering the exchange.

- **Host-mediated native-Responses compaction bridge** (gh
  [#167](https://github.com/Dicklesworthstone/pi_agent_rust/issues/167)):
  `ctx.compact(preparation, { strategy: "openai-responses-native", request })`
  lets an extension (e.g. pi-better-compaction) compose the compact request —
  including replaying its previously stored opaque window as `input` — while
  the host sanitizes it (allowlisted fields only, credential-shaped keys
  rejected, model pinned to the session's own), POSTs it to the provider's
  sibling `…/responses/compact` endpoint under the session's credentials, and
  returns `{ summary, firstKeptEntryId, tokensBefore, details }` with
  `details.compactedWindow` (plus `compactResponseId`/`createdAt` when the
  endpoint reports them). Credentials never cross into extension JS; any
  bridge failure rejects so the plugin fails open to default compaction. The
  round-trip runs under the dedicated long-running compact event budget
  (gh #178).

- **ftui render caching, busy indicators, and compact markdown spacing** (gh
  [#201](https://github.com/Dicklesworthstone/pi_agent_rust/issues/201),
  [#202](https://github.com/Dicklesworthstone/pi_agent_rust/issues/202),
  [#203](https://github.com/Dicklesworthstone/pi_agent_rust/issues/203)):
  the ftui conversation view caches rendered markdown per entry (flushed on
  theme/width changes), shows a busy spinner chain while a turn is in
  flight, and tightens inter-block markdown spacing.

- **Checkpoint retries with topology preservation**: `/retry` now stages and
  commits provider retries while preserving sibling parent topology, and
  provider retries are vetoed when session persistence fails so a retry can
  never silently outrun a session that is not being saved.

- **Bash mediation hardening**: stronger allow-pattern anchoring and command
  classification (`shred` now classifies as a disk wipe).

- **MCP/RPC transport and extensions-host wave**: multiplexed MCP transport
  with streamable-HTTP protocol contract tests, refined RPC method routing,
  handler dispatch and response framing, SSE event handling, extension
  registration tests, preserved extension spec headers/type alias/cwd, and
  WASM host refinements.

### Fixed

- **GitHub Copilot: a configured catalog `base_url` no longer redirects the
  OAuth token exchange** (gh
  [#191](https://github.com/Dicklesworthstone/pi_agent_rust/pull/191)): the
  per-model `base_url` (e.g. `https://api.individual.githubcopilot.com`) is a
  chat-completions endpoint hint, like every other provider, but it was fed
  into the GitHub REST API base — so the `copilot_internal/v2/token` exchange
  was sent to the chat endpoint and failed. `base_url` now pins the
  chat-completions endpoint (winning over the endpoint the token-exchange
  response supplies); the exchange itself stays on `api.github.com` unless
  `PI_COPILOT_GITHUB_API_BASE` moves it (GHE/data residency).

- **Bare model-id selection now warns when it skips an unready custom
  provider** (gh
  [#189](https://github.com/Dicklesworthstone/pi_agent_rust/issues/189)):
  selecting a bare model id that also exists under a custom provider whose
  credentials are missing silently routed to the built-in provider. Exact
  `provider/model` selection was and remains custom-first (regression test
  added); the bare-id fall-through now surfaces a startup warning naming the
  skipped provider and how to select it explicitly.

- **Approval mode `ask` now actually prompts instead of denying silently**
  (gh [#196](https://github.com/Dicklesworthstone/pi_agent_rust/issues/196),
  [#198](https://github.com/Dicklesworthstone/pi_agent_rust/issues/198)):
  the documented default approval mode never prompted anywhere — the CLI
  stack set the approval state without a handler, so every gated tool call
  hit the deny-by-default branch with a reason the user never saw, and the
  ftui stack ignored the approval mode entirely. Every interactive surface
  (classic TUI, ftui, RPC) now renders a real Allow/Deny card through the
  ask machinery; every non-affirmative outcome (deny, dismissal, timeout,
  missing surface) maps to a deny with an explicit reason the model can
  relay. Print mode still fails closed, now with an explicit
  "prompt unavailable" reason.

- **virtiofs/FUSE bind mounts no longer fail every file write** (gh
  [#193](https://github.com/Dicklesworthstone/pi_agent_rust/issues/193)):
  virtiofs (Docker Desktop devcontainers) assigns a fresh inode during
  rename(2), so post-rename dev/ino verification reported "atomic
  replacement target changed" after every successful write. When the
  identity check fails, verification falls back to content proof (size +
  SHA-256 through the pinned parent descriptor); kernel-backed filesystems
  never take the fallback, so the safety property is unchanged there.

- **TUI interaction wave** (gh
  [#206](https://github.com/Dicklesworthstone/pi_agent_rust/issues/206),
  [#197](https://github.com/Dicklesworthstone/pi_agent_rust/issues/197),
  [#200](https://github.com/Dicklesworthstone/pi_agent_rust/issues/200),
  [#205](https://github.com/Dicklesworthstone/pi_agent_rust/issues/205),
  [#194](https://github.com/Dicklesworthstone/pi_agent_rust/issues/194)):
  resize preserves the reading position instead of snapping to the bottom,
  and ftui scroll clamping honours the real rendered line count so long
  sessions scroll all the way up (#206); `/new` restores the configured
  default thinking level instead of hard-coding off, and the thinking badge
  no longer flips under session-lock contention (#197); terminal tab titles
  carry the session name in both TUIs, updated on `/name`, `/resume`,
  `/new`, and named launch (#200); Ctrl-C in ftui aborts the in-flight
  turn instead of waiting out the provider stream (#205); Windows Terminal
  is recognized via `WT_SESSION` so synchronized output stops frame tearing
  (#194).

- **Glamour preset heading backgrounds cleared** (gh
  [#195](https://github.com/Dicklesworthstone/pi_agent_rust/issues/195)):
  headings rendered theme-accent-on-preset-purple (unreadable for most
  accents); presets' fixed ANSI heading backgrounds are cleared so headings
  render as accent on the document background.

- **`/resume` no longer lists the same session twice** (gh
  [#199](https://github.com/Dicklesworthstone/pi_agent_rust/issues/199)):
  rows sharing a session id are collapsed after the index/directory-scan
  merge (symlinked roots, macOS `/tmp` vs `/private/tmp`, dual `.jsonl` +
  `.sqlite` persistence), keeping the most recently modified representative.

- **Interactive session integrity**: tree navigation stages unconfirmed
  saves so they cannot claim success, save errors surface instead of being
  swallowed, and JS extension session mutators are fenced with
  `SessionActionOrigin` so stale forked-JS lifecycles cannot mutate sessions
  they no longer own; MCP HTTP sessions are no longer abandoned on
  initialize/close races; blocked JS hostcalls are cancelled at the root
  task deadline.

### Changed

- fsqlite updated to 0.3.14 (FTS5 stock-compat + checkpoint watermark).
- fs4 upgraded to 1.1 (FileExt 1.x API).
- Full clippy/rustfmt sweep across bin, example, and test targets.

## [v0.3.0] — 2026-08-21 — Release

First published release since [v0.1.23](https://github.com/Dicklesworthstone/pi_agent_rust/releases/tag/v0.1.23).
This release also ships everything documented under the unpublished
[v0.2.0](#v020--2026-08-06--unpublished-milestone) milestone below — users
upgrading from v0.1.23 should read both sections. Roughly 450 commits; the
dominant arc is the OMP-ADOPT capability wave (`bd-cv653` epic in
[`.beads/issues.jsonl`](https://github.com/Dicklesworthstone/pi_agent_rust/blob/main/.beads/issues.jsonl)),
a pure-Rust session-storage engine swap, and a hardening pass over the
interactive TUI driven by real end-to-end stress testing.

### Breaking Changes

- **Token accounting moved from the `chars/4` heuristic to real BPE tables**
  (O200k/Cl100k via the default-on `bpe-tokens` feature). Compaction
  thresholds and cut points shift for existing sessions; disabling the
  feature restores the old heuristic
  ([`b91f6a3c`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b91f6a3c)).
- **Extension discovery is manifest-only** — all inference heuristics
  (sibling-entry discovery, workspace-bundle clustering, `examples/` scans,
  node_modules fallback) were removed for upstream parity. Extensions not
  declared in `package.json#pi.extensions` or the conventional `extensions/`
  directory stop loading
  ([`3f37f46a`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/3f37f46a)).
- **Workspace trust-on-first-use** — project-local `.pi/settings.json`
  packages and `.pi/extensions/` no longer execute on plain startup;
  non-interactive launches fail closed. Automation needs `--trust`,
  `PI_WORKSPACE_TRUST=1`, or global `trustAllWorkspaces`
  ([`17faf856`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/17faf856), GH #151).
- **Session storage engine swapped to FrankenSQLite** — session index and
  SQLite-backed sessions run on the pure-Rust fsqlite engine instead of
  libsqlite3-sys. `Error::Sqlite` now wraps typed `fsqlite::FrankenError`
  variants (SDK-visible), a new sidecar file family appears next to session
  stores, and the release binary size budget moved from 22 to 26 MiB
  ([`432c90cc`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/432c90cc)).
- **Tool schema surface is tiered** — non-essential tools leave the provider
  schema by default and become reachable through the new `xdev`
  dispatcher (`list/describe/run/promote`), with `tools.loadMode.<name>`
  overrides; `--tools` still wins
  ([`319f70ef`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/319f70ef)).
- **MCP servers no longer inherit the ambient environment** — stdio servers
  get a PATH/HOME/locale/temp/TERM allowlist (`MCP_ENV_ALLOWLIST`); servers
  depending on ambient tokens must be configured explicitly
  ([`2da01cbc`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2da01cbc)).
- **SDK/embedder struct changes** — `AgentConfig` gains `keyword_settings`,
  `turn_recovery`, and `max_time` fields; `PiApp::new` takes an
  `mcp_manager` argument; SDK sessions now emit Anthropic prompt-cache
  breakpoints (short retention) by default, overridable via
  `PI_CACHE_RETENTION=long|none`
  ([`9ec0ab34`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9ec0ab34)).
- **Image decoding narrowed** to jpeg/png/gif/webp; avif/exr/tiff/qoi/bmp are
  no longer compiled into default builds
  ([`2f6c227b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2f6c227b)).

### Features — code intelligence and execution tools

- **`lsp` tool** — 14 operations over child language servers (JSON-RPC over
  stdio, per-server registry, rename/definition/diagnostics), with
  `lsp.servers` config merged over built-in defaults
  ([`912a4650`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/912a4650)).
- **`debug` tool** — 28 DAP operations with adapter auto-selection
  (lldb-dap, debugpy, dlv)
  ([`2db8f6b1`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2db8f6b1)).
- **`eval` tool** — persistent Python and QuickJS kernels with cell
  semantics, trailing-expression repr, a tool-bridge whitelist, and
  top-level `await`
  ([`ee942ba2`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ee942ba2)).
- **`ast_grep` / `ast_edit`** structural search and rewrite tools
  ([`1952d084`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1952d084)).
- **Bash execution hardening** — every spawn is classified against
  `bash.mediation` (`off|warn|block-critical|block-high`) before exec;
  `portable-pty` gives isatty-requiring commands a real tty (`PtyMode
  off|always|auto`); `bash {background: true}` returns a job id managed by
  the new `jobs` tool; the `hub` tool supervises PTY services with
  readiness gates
  ([`ca14c3ab`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ca14c3ab),
  [`da62aebf`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/da62aebf),
  [`b8e39600`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b8e39600)).

### Features — web, integrations, and interop

- **`web_search` tool** with a nine-rung ranked provider chain (keyed:
  perplexity/brave/tavily/exa/jina/kagi; keyless: duckduckgo/startpage/
  mojeek), per-rung circuit breaking, `site:`/`after:` filters, and
  canonical-URL dedupe
  ([`45181b06`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/45181b06)).
- **URL-aware `read`** — http(s) paths return reader-mode markdown with
  SSRF default-deny for private targets; internal `skill:// prompt://
  pr:// issue:// ssh://` URL schemes route through the same tool
  ([`f5e2987a`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f5e2987a),
  [`a0d31499`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/a0d31499)).
- **MCP client** — unified registry over native (`.pi/mcp.json`,
  `--mcp-config`) and foreign (`.claude/.cursor/.windsurf/.gemini/.codex`)
  configs, fingerprint-bound trust lifecycle, stdio + streamable-HTTP
  transports, `mcp__<server>__<tool>` wrappers, and a `/mcp` command
  ([`952fb3bd`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/952fb3bd)).
- **`github` tool** (`gh`-backed pr/issue/run operations) and
  **`pi import --from-claude|--from-codex`** for idempotent foreign-session
  import
  ([`506a76ae`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/506a76ae),
  [`ddc075d9`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ddc075d9)).
- **Richer JS extension host** (GH #167) — `buildSessionContext`,
  `convertToLlm`, `modelRegistry.find`, native `ctx.compact()`, typed
  subagent results validated against per-task JSON Schemas, and
  `before_provider_request` hooks on all JSON-body provider routes
  ([`cd9c2bfc`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/cd9c2bfc),
  [`9974d79d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9974d79d)).

### Features — model routing and resilience

- **Model roles** (`modelRoles` settings, `--smol/--slow/--plan` flags,
  `/model roles`) with cheap auto-titling and task-role subagents
  ([`d5b8cf72`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d5b8cf72)).
- **Failover chains** — `retry.fallbackChains` continues a turn on the next
  configured model after classified transient failures, with cooldowns and
  per-turn caps; auth failures never fail over. Plural env credential
  rings (`OPENAI_API_KEYS`-style) rotate keys with per-key backoff
  ([`bbc68341`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/bbc68341)).
- **Dialect repair for weak models** — text-emitted tool calls (bare JSON,
  fenced blocks, `<tool_call>` tags) are repaired into structured calls
  through the normal executor with strict anti-false-positive rules
  ([`89a15c22`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/89a15c22)).
- **Advisor** — a second-model turn reviewer with fail-closed isolation
  (`/advisor`)
  ([`b0c6dd59`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b0c6dd59)).

### Features — session control and agent ergonomics

- **Checkpoints** — `/checkpoint`, `/rewind` (collapse-with-report),
  `/fresh`, `/retry`, and a `--max-time` wall-clock cap
  ([`b3723e4d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b3723e4d)).
- **`/undo` and `/redo`** over a content-addressed snapshot recorder for
  file-mutating tools
  ([`dd77beaa`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/dd77beaa)).
- **Turn recovery** — deterministic unexpected-stop classifier with capped
  auto-continue
  ([`1ba1e39d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1ba1e39d)).
- **`pi handoff`** (schema `pi.handoff.v1`, secret-screened) and
  **`pi commit`** (dependency-ordered atomic commit splitting)
  ([`d59bffa7`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d59bffa7),
  [`644a077d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/644a077d)).
- **`ask` and `todo` tools** are now default-enabled: structured mid-turn
  option cards across TUI/RPC/SDK, and a persistent session task list with
  a footer progress line
  ([`bba4345f`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/bba4345f),
  [`6ccdea44`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6ccdea44)).
- **Plan mode** — read-only planning with `submit_plan` and an approval
  gate, plus RPC commands and approval modes
  (`--approval-mode`, `--yolo`, `/approval`)
  ([`be2a71c2`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/be2a71c2),
  [`af47798d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/af47798d)).
- **Memory bank (opt-in)** — per-project SQLite+FTS5 store behind
  `memory.backend = local` with `retain/recall/reflect/memory_edit/learn`
  tools and a managed-skills tier
  ([`3be3a829`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/3be3a829)).
- **Magic keywords** — prose-only `ultrathink`/`orchestrate`/`workflowz`
  triggers with a grammar-aware tokenizer, plus time-traveling stream rules
  with mid-stream abort/injection (`pi rules`, `/omfg`)
  ([`3aac814f`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/3aac814f),
  [`441ffaa6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/441ffaa6)).
- **Compaction shake mode** — `/compact shake` reclaims context by dropping
  oversized tool-result payloads deterministically with zero LLM calls;
  the automatic policy shakes first and escalates to an LLM summary only
  if still over threshold
  ([`2a6607bf`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2a6607bf)).

### Features — operator surface

- **`pi self-update`** with fail-closed SHA-256 verification, package-manager
  detection, and atomic swap with rollback
  ([`f16763f2`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f16763f2)).
- **Shell completions** — `pi completions bash|zsh|fish` from the live clap
  graph, plus a `pi __complete` protocol serving live model/session
  candidates
  ([`09e8dcc4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/09e8dcc4)).
- **`pi usage` / `/usage`** — provider credit/quota readers (OpenRouter,
  Moonshot, Copilot)
  ([`f6be31da`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f6be31da)).
- **FrankenTUI preview** — an experimental alternative TUI behind
  `pi --ftui` (default-off feature): tail-follow scroll, modal pickers,
  extension bridging, and an `--inline` mode that preserves shell
  scrollback
  ([`41dfdb7e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/41dfdb7e)).
- **`/theme auto`** terminal light/dark detection
  ([`6b7ac35c`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6b7ac35c)).

### TUI reliability (HN-feedback hardening wave)

- Tracing output can no longer paint over the alt-screen transcript: logs
  divert to `<global_dir>/logs/tui.log` while the TUI owns the terminal
  ([`41e97d31`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/41e97d31)).
- Tool, `!cmd`, and extension-command output is sanitized before entering
  the transcript (CSI/OSC/DCS/SOS/PM/APC sequences and C0 controls
  stripped; CR-rewritten progress bars normalized)
  ([`1d723625`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1d723625),
  [`f6df955f`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f6df955f)).
- Tool transcript blocks now show what ran (`$ <command>` headers keyed by
  tool id so parallel tools can never mislabel each other), tool
  completions no longer yank a scrolled-up reader to the bottom, the slash
  menu no longer vanishes on short prefixes like `/t`, and skills are
  discoverable from a bare `/`
  ([`c98ac8fd`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c98ac8fd),
  [`9d184467`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9d184467)).
- User, system, and tool lines hard-wrap to the terminal width; long diff
  lines clamp to the pane; scroll no longer rebuilds the conversation
  twice per wheel tick; memory-pressure tiers now work on macOS (RSS via
  sysinfo)
  ([`28a798d4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/28a798d4),
  [`7c391723`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7c391723)).
- New end-to-end coverage: a tmux stress lane drives 35 sequential real
  tool executions through the release-shaped binary and asserts scroll
  integrity afterward; VCR request templates are now derived from the live
  tool registry with a shape-parity guard so cassettes cannot silently
  drift
  ([`9b0f2841`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9b0f2841),
  [`8b43a2bf`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/8b43a2bf)).

### Fixes

- Anthropic prompt caching: 1h TTL emitted only on the first-party API;
  last-user-block caching with empty system omitted; foreign reasoning
  signatures dropped on model switch
  ([`1d817ab0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1d817ab0),
  [`5e20d9df`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/5e20d9df)).
- Custom model catalogs honor `thinkingFormat`/`thinkingLevelMap` (GH #166)
  and Bearer auth for OpenAI-family providers with an `apiKey`
  ([`281c2984`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/281c2984),
  [`d5d8d276`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d5d8d276)).
- OpenAI Responses replay hardened (merged `msg_` parts, gated `fc_` ids,
  lossless reasoning item-id replay)
  ([`5432397d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/5432397d)).
- `grep` results respect the workspace-root `.gitignore`; path-shaped
  `find` globs and pinned-file context reads fixed; the `/login` provider
  table, template completions, and subagent output fencing hardened
  ([`317b0293`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/317b0293),
  [`72602d1d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/72602d1d)).
- A legacy `~/.pi/skills` directory now triggers a warning instead of a
  silent no-op
  ([`81f3c646`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/81f3c646)).

### Performance

- In-process grep/find engines replace external `rg`/`fd` shell-outs by
  default
  ([`b7724e62`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b7724e62)).
- SDK embedders default to short Anthropic prompt-cache retention, closing
  a full-input-price-every-turn cost leak
  ([`9ec0ab34`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9ec0ab34)).
- Binary size: image stack trimmed to decode-only jpeg/png/gif/webp;
  parallel rustc front-end enabled for builds
  ([`2f6c227b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2f6c227b),
  [`9d4872a0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9d4872a0)).


## [v0.2.0] — 2026-08-06 — Unpublished milestone

> This version was prepared and set in `Cargo.toml` but was never tagged or
> published (no GitHub Release, no crates.io upload). Its changes first ship
> in [v0.3.0](#v030--2026-08-21--release) above.

### Breaking Changes

- **The Rust SDK now boxes in-process prompt results** —
  `SessionPromptResult::InProcess` carries `Box<AssistantMessage>`. SDK callers
  that construct or pattern-match this variant must account for the box.
- **Assistant stop metadata is richer** — `AssistantMessage` adds optional
  structured `stop_details`, `pi::sdk` now exports `StopDetails`, and
  `StopReason` adds `PauseTurn` and `Refusal`. Downstream `AssistantMessage`
  struct literals must initialize the new field (normally with `None`), and
  exhaustive `StopReason` matches must handle the new variants.
- **The minimum supported Rust version is now 1.95** — published crate metadata
  declares Rust 1.95, while repository release builds remain reproducibly
  pinned to `nightly-2026-07-05`.
- **Static model-catalog lookup is now fallible** —
  `pi::providers::static_registry_models` returns `Result<Vec<String>>` so
  malformed, unsafe, or resource-exceeding local catalog data cannot be
  mistaken for a valid empty fallback.
- **Fetched-catalog persistence is provenance-bearing** — the public
  `persist_provider_model_catalog` API now accepts a `ProviderModelCatalog`
  rather than arbitrary provider/model rows, and that catalog's fields are
  private with read-only accessors. The generated on-disk schema advances from
  `pi.models.fetched.v1` to `pi.models.fetched.v2`. Pi preserves v1 bytes;
  move `models.fetched.json` aside first, then run a verified live
  `--fetch-models <provider> --refresh-models --persist-models` refresh to
  create the v2 catalog.
- **Runtime credentials now outrank `models.json` credentials** — explicit,
  ambient, stored, or external-provider credentials are used before a
  provider route's `apiKey`; the route value is now a fallback. Live catalog
  discovery and inference therefore use the same credential precedence.

### Features

- **Native, opt-in subagent orchestration** — the ninth built-in tool can run
  one named child agent, bounded parallel tasks, or a sequential chain. Child
  processes inherit the parent environment (including auth/router variables),
  apply each agent definition's model, reasoning, skill, and configured-or-default
  tool list, stream structured progress, and are cancelled and reaped with their
  parent. Addresses [#132](https://github.com/Dicklesworthstone/pi_agent_rust/issues/132),
  [#144](https://github.com/Dicklesworthstone/pi_agent_rust/issues/144), and
  [#145](https://github.com/Dicklesworthstone/pi_agent_rust/issues/145).
- **Provider and model parity improvements** — Anthropic `pause_turn` responses
  resume with a bounded continuation budget, refusal details remain structured,
  extension-registered providers can stream through the provider factory, and
  the built-in catalog includes GPT-5.6 Sol, Terra, and Luna seeds.
- **Live provider catalogs are usable outside the TUI** — `--fetch-models`
  prints model IDs and exits, `--refresh-models` requires a genuine live
  response, and `--persist-models` atomically records only verified live or
  same-process-cache results in `models.fetched.json`. Persisted provider/model
  membership carries a fetch timestamp and non-secret endpoint/transport
  fingerprint that excludes credential, URL-query, and header values; rows are
  ignored with an actionable error if the current route shape no longer
  matches, while credential rotation remains valid. Separate CLI invocations
  start with an empty in-memory cache. The generated catalog feeds future
  `--list-models` and interactive model pickers without rewriting or overriding
  hand-authored `models.json`. Fixes
  [#150](https://github.com/Dicklesworthstone/pi_agent_rust/issues/150).
- **Retired GitHub Models routing removed** — the `github-models` preset and
  dead upstream autocomplete rows are no longer exposed after GitHub retired
  the service on 2026-07-30. The distinct `github-copilot` native provider
  remains supported.
- **Injectable model credential resolution** — harnesses and SDK embedders can
  load the model registry without ambient process credentials affecting model
  availability, while production continues to use `AuthStorage`.

### Reliability and Release Integrity

- **Truncated tool calls fail explicitly** — a provider token limit reached
  while a tool call is incomplete now ends the turn as an error instead of
  silently treating an unusable partial call as a normal length stop. Fixes
  [#148](https://github.com/Dicklesworthstone/pi_agent_rust/issues/148).
- **File-lock ownership is identity-aware** — long-held locks refresh a
  heartbeat, stale reclaim checks ownership, and displaced owners cannot remove
  a replacement lock directory.
- **Model-catalog filesystem policy is deterministic under root and ordinary
  users** — reads enforce the effective Unix owner/group/other class on both
  files and traversed directories. Generated-catalog persistence preflights
  target and directory read/write/search access before creating directories,
  locks, or temporary files, and rejects final symlinks without mutation.
- **Concurrency-sensitive tests are deterministic** — RPC crash-recovery
  checkpoints, process-wide current-directory mutation, remote-worker fixtures,
  and extension memory/scanner cases now isolate their shared state.
- **Extension corpus scans are read-only by default** — ordinary test runs now
  validate the committed entry-point scan in place and keep auxiliary scan
  results in memory, so an ignored generated file cannot contaminate the
  fail-closed must-pass source snapshot. Maintainers can regenerate scan
  artifacts explicitly with `PI_GENERATE_EXT_ENTRY_SCAN=1`.
- **Release builds no longer compile duplicate process-inspection stacks** —
  the direct `sysinfo` dependency now matches the version already used by the
  runtime. This preserves process-tree behavior while reducing binary-size
  pressure.
- **Embedded release resources are losslessly size-optimized** — deterministic
  gzip and compile-time LZSS encoding preserve the exact source bytes while
  avoiding duplicate large text literals in the executable. The release-only
  LLVM machine outliner further reduces repeated instruction sequences without
  changing development/test profiles; round-trip, CLI-parity, and executable
  hardening checks guard the shipping path.
- **Extension filesystem fallback is more robust** — a denied host `readdir`
  no longer aborts the filesystem shim before later fallback paths are checked.
- **Extension VFS isolation is enforced end to end** — registered roots under
  `/tmp` remain host-backed while unrelated scratch paths stay private per
  extension; cached data, every hop of virtual symlink resolution, and shared
  file-descriptor operations are re-authorized for the active extension. The
  raw shared VFS state is no longer exposed to extension code.
- **Extension reloads use fresh JavaScript realms** — reset-time registry and
  intrinsic checks are hygiene evidence before dropping a realm, not authority
  to reuse arbitrary mutable module/global state. Versioned transpile-cache
  artifacts remain reusable across cold owner-isolated realms.
- **Context-evidence suppression is deterministic** — duplicate stale/unsafe
  suppression records are collapsed per source and reason while the complete
  excluded-item audit trail is retained.
- **Release evidence fails closed** — must-pass extension evidence is bound to
  the exact authoritative inclusion-list identities, corresponding validated
  manifest metadata, source-tree/inclusion-list/manifest digests, run lineage,
  non-skipped per-extension events, and exact declared runtime registrations.
  Stale, smaller, or identity-expanded historical evidence cannot certify a
  release. PiJS tool-call regression inputs now require exactly 2,000
  executable-path-verified perf-profile QuickJS iterations through the
  production extension manager; the 1-call lane gates arithmetic mean latency
  and the 10-call lane gates
  aggregate throughput. Debug, unverified-profile, preview, native-comparison,
  explicitly ineligible, malformed, stale, and uncontrolled host-page-cache
  load records cannot satisfy their respective gates. These checks gate
  performance-claim admission. v0.2.0 remains explicitly
  performance-claims-NOT-authorized because its checked-in budget summary is a
  valid blocked/NO_DATA artifact; publication may proceed only without
  quantitative or global performance claims. The producer and validator share
  the canonical G01–G12 contract. The v2 claim contract also pins the complete
  19-budget inventory and requires every declared budget to have data and pass
  before its global performance-authorization boolean can become true; CI-only
  counters remain additional diagnostics rather than an authorization loophole.
  Per-target build manifests now identify selected sibling-project crates by
  their locked registry version, source, and checksum instead of attributing
  binaries to unrelated sibling repository HEADs.
- **Cargo-audit vulnerability findings are remediated** — the lockfile
  advances `anyhow`, `crossbeam-epoch`, `event-listener`, `memmap2`,
  `plist`/`quick-xml`, and the optional Wasmtime component host to their
  patched release lines. Warning-only upstream maintenance inventory remains
  tracked separately. Wasmtime 47 compatibility also uses a movable owned
  runtime guard and gains real component load, call, trap, and malformed-input
  coverage.

### Internal

- Decomposed the extension monolith behind the stable `src/extensions.rs`
  façade: manager orchestration, protocol/reactor, filesystem, exec mediation,
  permission drift, event coalescing, native/Wasm runtime, and
  characterization-test domains now live in focused `src/extensions/` modules
  while public type definitions and import paths remain in the façade. Addresses
  [#130](https://github.com/Dicklesworthstone/pi_agent_rust/issues/130).
- Extracted the extension compatibility scanner into its own module while
  preserving the public compatibility contract and expanded the conformance,
  governance, provider, SDK, RPC, and swarm evidence suites.

## [v0.1.23] — 2026-07-28 — Release

### Features

- **First-class `max` thinking level above `xhigh`** — `--thinking max`,
  `/thinking max`, ACP `session/set_config_option`, and RPC
  `available_thinking_levels` all accept the new 7th level. Anthropic
  adaptive-thinking models send `output_config.effort: "max"` (Opus 4.6 /
  Sonnet 4.6 accept `max` without `xhigh`, per the documented effort matrix);
  DeepSeek reasoning models send `reasoning_effort: "max"` (with `xhigh`
  keeping its historical `"max"` mapping so existing configs are unchanged);
  models without a `max` wire value clamp to `xhigh`/`high`. Legacy
  budget-based thinking gains a `thinking_budgets.max` slot (default `65536`).
  Fixes [#139](https://github.com/Dicklesworthstone/pi_agent_rust/issues/139).
- **Atlas Cloud provider preset** — `atlascloud` (aliases `atlas-cloud`,
  `atlas`) routes through the OpenAI-compatible chat-completions adapter at
  `https://api.atlascloud.ai/v1` with `ATLASCLOUD_API_KEY` /
  `ATLAS_CLOUD_API_KEY`. From
  [#141](https://github.com/Dicklesworthstone/pi_agent_rust/pull/141),
  implemented independently after verifying the live service.

- **Newer z.ai (GLM) and MiniMax models in the registry** — the model catalog
  now includes z.ai **GLM-5.1** (`glm-5.1`, 200K context) and **GLM-5.2**
  (`glm-5.2`, 1M context) under the `zai` provider, and **MiniMax-M3**
  (`MiniMax-M3`, 1M context) under both `minimax` and `minimax-cn`. The
  upstream provider-id snapshot is updated so the mainland `zhipuai`/BigModel
  endpoint and the `zai-coding-plan`/`zhipuai-coding-plan`/`minimax-coding-plan`
  routing presets also surface these ids. Context windows, max-output ceilings,
  pricing, and reasoning support are taken from the published
  [models.dev](https://models.dev) catalog and verified against the official
  [z.ai](https://docs.z.ai) and [MiniMax](https://platform.minimax.io) API docs.
  Select them with e.g. `pi --provider zai --model glm-5.2` or
  `pi --provider minimax --model MiniMax-M3`. Fixes
  [#115](https://github.com/Dicklesworthstone/pi_agent_rust/issues/115).
- **`/mcp` slash command** — reports MCP (Model Context Protocol) server
  status in the interactive TUI instead of returning "Unknown command". Lists
  any MCP servers an installed extension has registered and clarifies that Pi
  does not read standalone MCP config files (`.agents/mcp.json`,
  `.pi/mcp.json`, `~/.pi/agent/mcp.json`). Fixes
  [#112](https://github.com/Dicklesworthstone/pi_agent_rust/issues/112).

### Bug Fixes

- **`--mode rpc` no longer drops or hangs the turn when stdin closes**
  — piping a single command (`printf '{"type":"prompt",...}' | pi --mode
  rpc`) tore the session down while the prompt task was still starting or
  streaming: current builds silently lost every event after the ack, older
  builds hung after `turn_start`. The RPC loop now drains in-flight work at
  EOF (streaming turns with retries and queued steering/follow-ups,
  extension commands, auto-compaction, background bash), cancels extension
  UI requests that can no longer be answered, guards the activity flags
  against panic/cancellation leaks, and flushes the stdout writer behind a
  shutdown sentinel so the full stream through `agent_end` reaches the
  client. Fixes
  [#137](https://github.com/Dicklesworthstone/pi_agent_rust/issues/137).
- **Startup no longer probes the npm registry for installed packages** —
  installed exact and conventional-range npm specs are now satisfied
  locally (ranges like `npm:pkg@^1.2.0` previously re-ran a full
  `npm install` on every startup, and dist-tag specs could fail startup
  lock verification), `npm root -g` runs at most once per resolution pass,
  and `pi update` refreshes ranges/dist-tags while exact pins stay pinned,
  matching upstream TypeScript pi semantics. Lock entries whose stored
  `pinned` classification predates this change rotate cleanly instead of
  hard-failing verification. No new dependencies. From the report in
  [#140](https://github.com/Dicklesworthstone/pi_agent_rust/pull/140).
- **CI gates repaired on main** — `tests/e2e_transient_retry_resume.rs` is
  registered in the suite-classification and traceability registries
  (caught via
  [#135](https://github.com/Dicklesworthstone/pi_agent_rust/pull/135));
  the provider-metadata snapshot suite reflects reality again (95 canonical
  providers / 51 aliases, including previously unregistered `cursor`,
  `llamacpp`, and `mistralrs`); and `clippy --all-targets -- -D warnings`
  is clean again (six `future_not_send` guard-across-await sites converted
  to `OwnedMutexGuard`).
- **Windows `WSAENOTCONN` retry now also fires for TLS errors surfaced through
  non-`Io` variants** — `is_retryable_not_connected_tls` walks the `TlsError`
  source chain in addition to matching the direct `Io` variant, so a "socket
  not connected" (os error 10057) reported via the TLS library is still
  detected and retried with a fresh connection. Hardens
  [#111](https://github.com/Dicklesworthstone/pi_agent_rust/issues/111) /
  [#106](https://github.com/Dicklesworthstone/pi_agent_rust/issues/106).
- **Streamed tool-call partials carry id/name from the first delta**
  ([#129](https://github.com/Dicklesworthstone/pi_agent_rust/issues/129)),
  **fsync refusals on virtiofs/FUSE filesystems no longer fail writes**
  ([#136](https://github.com/Dicklesworthstone/pi_agent_rust/issues/136)),
  and the extension compatibility layer supports current Pi package APIs
  (pi-subagents 0.34.0 import contract; groundwork for
  [#132](https://github.com/Dicklesworthstone/pi_agent_rust/issues/132)).

### Internal

- Async runtime migrated to **asupersync 0.3.9** with `OwnedMutexGuard` at
  every spawned lock site; the fuzz workspace dropped its stale asupersync
  git-rev pin and re-locked on the published crate.

## [v0.1.22] — 2026-07-10

First version published to crates.io since `0.1.18` (the `v0.1.19`–`v0.1.21`
tags never reached crates.io because the Publish workflow was missing the
`CARGO_REGISTRY_TOKEN` secret; the secret is now configured — see
[#127](https://github.com/Dicklesworthstone/pi_agent_rust/issues/127)).

### Bug Fixes

- **Streaming tool-call arguments now reach RPC/ACP clients** — the #124 fix
  grew the tool-call `arguments` on the provider's internal partial, but the
  partial message that `--mode rpc` / ACP clients actually receive is rebuilt
  in the agent loop, which left `arguments` as `null` on every
  `toolcall_delta` until the terminal event. The agent loop now accumulates
  the raw argument deltas per content index and applies the same best-effort
  partial-JSON completion, for every provider, so snapshot-based IDE
  frontends render large tool calls streaming in live. Verified by an
  end-to-end test that serializes agent events exactly as the RPC surface
  does. Fixes
  [#126](https://github.com/Dicklesworthstone/pi_agent_rust/issues/126).
- **Transient provider failures resume the turn instead of replaying it from
  the user message** — avoids re-executing tool calls that already ran.
  Fixes [#125](https://github.com/Dicklesworthstone/pi_agent_rust/issues/125).

### Maintenance

- Migrated to published **asupersync 0.3.6** (crates.io) and bumped the
  pinned toolchain to `nightly-2026-07-05` (required by `sysinfo 0.39`'s
  `cfg_select!`), with a mechanical clippy sweep for the newer nightly's
  strengthened lints.

## [v0.1.20] — 2026-06-13 — Tag-only

### Bug Fixes

- **Windows connect retries now survive `WSAENOTCONN` ("Socket is not
  connected")** — the HTTP client retries the TCP connect when Winsock reports
  `WSAENOTCONN`, and the error-classification logic walks the full
  `io::Error::get_ref` source chain so the code is detected even when it is
  wrapped several layers deep. A Winsock remediation hint is surfaced when the
  condition is hit. Fixes [#106](https://github.com/Dicklesworthstone/pi_agent_rust/issues/106).

### Internal

- Synced `Cargo.lock` to the released `0.1.19` dependency set.

## [v0.1.19] — 2026-06-11 — Tag-only

### Features

- **ACP dynamic configuration** — ACP mode supports `session/set_model` and
  `session/set_config_option`, so clients can switch the active model and tune
  config options mid-session.
  Fixes [#105](https://github.com/Dicklesworthstone/pi_agent_rust/issues/105).
- **ACP sessions can persist to disk** — `--session-dir` is honored in ACP mode,
  letting ACP-driven sessions be stored and resumed like interactive ones.
  Fixes [#102](https://github.com/Dicklesworthstone/pi_agent_rust/issues/102).

### Bug Fixes

- **System prompt emits date only (no clock time)** — the system prompt now
  carries a date-only stamp instead of a full timestamp, so the leading prompt
  prefix stays byte-stable within a day and provider KV caches are preserved
  instead of being invalidated on every turn.
  Fixes [#103](https://github.com/Dicklesworthstone/pi_agent_rust/issues/103).
- **`llamacpp` and `mistral.rs` are treated as keyless local providers** — these
  local OpenAI-compatible backends no longer demand an API key to be selectable.
  Fixes [#104](https://github.com/Dicklesworthstone/pi_agent_rust/issues/104).
- **Bundled TLS roots + cached connector** — the HTTP client uses bundled webpki
  roots and caches the TLS connector, avoiding slow per-request system trust-store
  parsing (notably the multi-second `SecTrustSettings` stall on macOS arm64).
  Fixes [#101](https://github.com/Dicklesworthstone/pi_agent_rust/issues/101).
- **Snapshot/override entries honored for native-adapter legacy providers** —
  `models.json` snapshot and `models-override.json` entries are no longer
  silently dropped for native-adapter providers (openai-codex, github-copilot,
  google-gemini-cli, google-antigravity).
  Fixes [#100](https://github.com/Dicklesworthstone/pi_agent_rust/issues/100).

### Internal

- Upgraded `asupersync` to `0.3.4`, dropping the `=0.3.2` pin (`0.3.3` was
  yanked).
- Pinned `rust-toolchain` to `nightly-2026-02-19` to stop clippy lint drift, and
  the publish workflow now emits the missing-token error on stdout.
- Docs: model examples use the `openai-completions` API id rather than `openai`.

## [v0.1.18] — 2026-06-05 — Release

### Features

- **TUI front-end is feature-gated behind a default-on `tui` feature** — SDK and
  library consumers can now build without compiling the terminal stack by
  disabling the `tui` feature, while default installs are unchanged.
  Fixes [#98](https://github.com/Dicklesworthstone/pi_agent_rust/issues/98).

### Internal

- The publish workflow fails loudly when `CARGO_REGISTRY_TOKEN` is missing, so
  crates.io publishes can no longer be silently skipped.
  Fixes [#99](https://github.com/Dicklesworthstone/pi_agent_rust/issues/99).
- Formatting and beads export housekeeping.

## [v0.1.17] — 2026-06-04 — Release

### Features

- **Configurable provider-aware HTTP request timeout** — request timeouts are now
  configurable and provider-aware, addressing spurious "Request timed out"
  failures on slow providers.
  Fixes [#90](https://github.com/Dicklesworthstone/pi_agent_rust/issues/90).
- **Dynamic model fetch with caching** — providers can fetch their live model
  list with a 5-minute TTL cache and a static-registry fallback; the static
  fallback is no longer cached so a transient fetch failure does not pin a stale
  list.

### Bug Fixes

- **GitHub Copilot sign-in works out of the box** — a default Copilot
  `client_id` is shipped and the Copilot device flow is wired into `/login`
  with an SSH/headless fallback, so login no longer requires manual client
  configuration.
  Fixes [#97](https://github.com/Dicklesworthstone/pi_agent_rust/issues/97).
- **Idle CPU churn from cursor blink removed** — the interactive front-end stops
  the cursor-blink repaint loop while idle so the async runtime can actually
  park.
- **Kimi-for-coding fallbacks modernized** — prefer K2.6/K2.5 over the legacy
  K2-thinking model as concrete fallbacks.

### Internal

- Release binary size budget raised from 20 MB to 25 MB; no-mock CI now gates
  only new violations via a `.no-mock-allowlist` file; fuzz target forced to
  `x86_64-unknown-linux-gnu` so ASan links against dynamic libc; trimmed 70 more
  stale `ext_conformance` artifact fixtures.

## [v0.1.16] — 2026-05-22 — Release

### Features

- **Configurable tool-iteration cap** — added `--max-tool-iterations <N>` CLI
  flag and `PI_MAX_TOOL_ITERATIONS` env var. Both override the historical
  hardcoded default of 50. Clamped to `[1, 1000]`; invalid or zero values
  fall back to 50 with a warning. Without this, long multi-step agentic
  tasks (multi-file refactors, multi-phase spec implementations) were
  forcibly stopped with no graceful handoff.
- **Soft handoff warning at 80% of the iteration cap** — when an agent
  crosses `(max * 4) / 5` tool iterations, the runtime injects a one-shot
  steering message ("Tool-iteration budget at ≥80%; begin graceful
  handoff per spec…") so the agent can self-pace into an
  `incomplete-handoff` envelope rather than being silently killed at the
  cap. Skipped for caps below 5 to avoid noise on tiny ceilings. Pairs
  with `--max-tool-iterations` to make iteration-aware-handoff protocols
  self-enforceable.

### Bug Fixes

- **Coding-plan providers are now selectable by `--provider` alone** —
  selecting a provider that has no models in the registry (the routing-only
  presets such as `zai-coding-plan`, `minimax-coding-plan`, and
  `kimi-for-coding`) previously failed with `No models available for
  provider …`. Such providers now synthesize an ad-hoc model entry from a
  per-provider default, honoring `config.default_model` only when it is
  paired with the same provider via `config.default_provider`.
- **Ad-hoc model entries resolve credentials from stored auth / env** —
  synthesized entries started with no API key, so `model_entry_is_ready`
  reported them as unconfigured even when valid credentials existed. Keys
  are now resolved when the entry is created (the SAP path keeps its own
  resolver), so readiness reflects reality.
- **Provider default model ids modernized** — `zai`/`zai-coding-plan` default
  to `glm-4.7` (was `glm-4.6`), `minimax`/`minimax-cn`/`minimax-coding-plan`
  default to `MiniMax-M2.7` (was `MiniMax-M2.5`), and the Kimi for Coding plan
  uses its stable virtual model id `kimi-for-coding`. The single defaults
  table now also feeds ad-hoc synthesis, eliminating duplication.
- **Active model auto-switches when it loses credentials** — when the selected
  model's credentials disappear mid-session, the interactive front-end switches
  to a still-ready model instead of failing the next turn.
  Fixes [#81](https://github.com/Dicklesworthstone/pi_agent_rust/issues/81).
- **Actionable hints for host/network-unreachable connect failures** — connect
  errors (host unreachable / network unreachable, e.g. the macOS arm64
  `EHOSTUNREACH` case) now surface a remediation hint instead of a bare OS error.
  Fixes [#88](https://github.com/Dicklesworthstone/pi_agent_rust/issues/88).

### Internal

- **`asupersync` upgraded to `0.3.2`**, fixing a post-session persistence worker
  that spun at ~500% CPU after a session completed.
  Fixes [#83](https://github.com/Dicklesworthstone/pi_agent_rust/issues/83).
- **Large QuickJS Node-shim conformance push** — extensive hardening of the
  embedded-runtime Node API shims, especially the global `Buffer` surface
  (encoding/length coercion, integer read/write bounds and validation, base64/hex
  decoding, `ArrayBuffer` sharing/offsets, byte-swap parity, single-byte
  encodings) plus `fs`/`crypto` shim fixes, tighter extension-VFS path scoping and
  hermetic fixtures, and fail-closed handling of non-primary entrypoint load
  errors. Adds the `@mariozechner/pi-ai` completion + model-registry host bridge.
- **Swarm operations + autopilot tooling** — deterministic swarm-replay engine
  and ingestor, `pi doctor` swarm checks (rch warm-target affinity planner,
  conflict predictor, reservation recommendations, affinity-proof gate), an
  autopilot dry-run next-action planner with budget-drift watcher and failure
  action catalog, a completion-audit generator, and a swarm operations runbook.
- Regenerate `rquickjs` bindings at build time on Android/Termux; track
  `scripts/skill-smoke.sh` and the `pi-agent-rust` skill so the installer
  regression harness passes in clean CI checkouts.

---

## [v0.1.15] — 2026-05-02 — Release

### Bug Fixes

- **Default OpenAI Codex model now prefers GPT-5.5 with xhigh reasoning** —
  startup, setup, and model-candidate resolution prefer `openai-codex/gpt-5.5`
  over older GPT-5.4 defaults, with fuzzy aliases covering GPT-5.5 model names.
- **RPC startup paths no longer accidentally behave like interactive TUI
  sessions** — the `--rpc` shortcut is parsed as an explicit RPC mode, avoids
  incompatible `--print` combinations, and skips interactive-only session-index
  maintenance.
- **Non-interactive exits are deterministic** — the CLI process exits after the
  selected mode returns, avoiding runtime-drop hangs after terminal shutdown.
- **Streaming and tool-call edge cases are fail-closed** — SSE EOF flushing is
  terminal across repeated polls, SIGPIPE trampoline exec failures propagate as
  tool errors, and Bun/Node extension helpers avoid invalid native argument
  shapes.
- **Filesystem and extension tests are confinement-aware** — grep output remains
  relative from symlinked working directories, Bun file-write coverage avoids
  escaping the extension root, and validation tolerates unvendored candidate-pool
  hits without weakening hard gates.
- **Release evidence writers honor off-repo target directories** — performance,
  lifecycle, provider-registry, and scenario harnesses now write artifacts under
  `CARGO_TARGET_DIR` when set, preventing release gates from failing on unwritable
  or missing repository `target/` paths.

### Internal

- Stabilize HTTP, model-registry, model-selector, provider backward-lock,
  non-mock compliance, and perf regression fixtures so the release compile,
  clippy, format, workspace test, and release-build gates run cleanly in the
  high-capacity release workspace.

## [v0.1.14] — 2026-04-28 — Release

### Bug Fixes

- **Slash dropdown Enter accepts highlighted entry** — When the autocomplete
  dropdown is open with a highlighted item (the user pressed Down to navigate
  to a specific entry), Enter now accepts the highlight and runs the selected
  command, matching the dropdown's own footer hint "Enter/Tab accept" and the
  convention used by fzf, vim completion, Slack/IRC slash menus, etc. The
  prior behavior — Enter submits the raw editor contents regardless of the
  highlight — is preserved when no item is highlighted, so users who never
  navigated keep the existing escape-hatch behavior.
  Fixes [#61](https://github.com/Dicklesworthstone/pi_agent_rust/issues/61).
  Regression tests in
  `src/interactive/tests.rs::enter_accepts_highlighted_autocomplete_item` and
  `enter_submits_when_no_autocomplete_item_highlighted`.

- **File mode bits preserved on session rewrite and tool write** — earlier
  release notes (51b7776d) for write-time mode preservation. Bug fix preserves
  permissions across session rewrites that previously stomped them.

### Features

- **User-overridable model list** — Drop a JSON file at
  `<config_dir>/pi/models-override.json` (or set `PI_MODELS_OVERRIDE` to point
  pi at a path elsewhere) to extend the bundled model snapshot at runtime. The
  override file uses the same shape as the bundled snapshot:

  ```json
  {
    "anthropic": ["claude-opus-4-7"],
    "openrouter": ["anthropic/claude-opus-4-7"]
  }
  ```

  Override entries union with the bundled snapshot (set semantics, deduped).
  Missing/blank/malformed files log a warning and are treated as empty so a
  typo never breaks startup. The model catalog cache fingerprint folds in a
  CRC of the override file so memoized consumers refresh correctly when the
  override changes. Documented in `docs/models.md`. Fixes
  [#60](https://github.com/Dicklesworthstone/pi_agent_rust/issues/60). This
  obsoletes the recurring one-line PRs that just add new model IDs to the
  bundled snapshot — drop them in your config instead.

- **claude-opus-4-7 in anthropic snapshot** — Anthropic shipped Opus 4.7 on
  2026-04-28; surfaced in `/model` autocomplete. Mirrors PR
  [#59](https://github.com/Dicklesworthstone/pi_agent_rust/pull/59) (closed in
  favor of independent implementation per project policy).

### Internal

- Refactor the snapshot ↔ override merge into a `merge_provider_model_ids`
  helper for testability.
- Address three nightly clippy lints in `package_manager.rs`,
  `extension_preflight.rs`, and `extensions.rs` that were blocking the
  `cargo clippy --all-targets -- -D warnings` CI gate.
- (Concurrent agent work also merged this cycle — see git log between
  v0.1.13 and v0.1.14 for the full set, including RPC lifecycle event
  refactors and permission recovery test probes.)

### Known Issues

- Seven pre-existing test failures in `src/app.rs::tests::select_model_*`,
  `src/rpc.rs::tests::auto_compaction_*`, and
  `src/session.rs::tests::test_continue_recent_*` predate this release. Tracked
  in beads `bd-d8v93` for follow-up.

---

## [v0.1.12] — 2026-04-23 — Release

### Bug Fixes

- **Actually fix Windows build.** v0.1.11 attempted to work around the published
  `sqlmodel-sqlite` 0.2.1 dynamic-link issue by adding `libsqlite3-sys` with
  `bundled-windows` as a top-level direct dep. That attempt failed because
  `sqlmodel-sqlite` 0.2.1 still declared `#[link(name = "sqlite3")]` (dynamic)
  without importing any item from `libsqlite3-sys`, so rustc elided the
  `libsqlite3-sys` rlib and dropped its build-script static-link directives
  before link time — leaving only the dynamic-link directive, which failed with
  `__imp_sqlite3_*: unresolved external symbol` on MSVC. Upgrading to
  `sqlmodel-sqlite` 0.2.2 picks up
  [`50e1aca`](https://github.com/Dicklesworthstone/sqlmodel_rust/commit/50e1aca)
  (always bundle via `libsqlite3-sys` feature `bundled`) and
  [`c8bb7d7`](https://github.com/Dicklesworthstone/sqlmodel_rust/commit/c8bb7d7)
  (pin the rlib with an explicit `#[link(name = "sqlite3", kind = "static")]`),
  which make the static-link directives actually survive into the link step.
  Fixes [#55](https://github.com/Dicklesworthstone/pi_agent_rust/issues/55).

### Dependencies

- Bump `sqlmodel-sqlite` and `sqlmodel-core` from 0.2.1 to 0.2.2.
- Drop the now-redundant `[target.'cfg(windows)'.dependencies] libsqlite3-sys`
  block and the FreeBSD `libsqlite3-sys` mirror of the same workaround. Both
  are subsumed by `sqlmodel-sqlite` 0.2.2 bundling sqlite on every target.

---

## [v0.1.11] — 2026-04-15 — Release

### Bug Fixes

- **Fix Windows build**: Add `libsqlite3-sys` with `bundled-windows` as a direct
  dependency. The published `sqlmodel-sqlite` crate was missing the
  `[target.'cfg(windows)'.dependencies]` section, causing
  `LINK : fatal error LNK1181: cannot open input file 'sqlite3.lib'` on MSVC.
  Fixes [#48](https://github.com/Dicklesworthstone/pi_agent_rust/issues/48).
- **Fix Windows compiler warnings**: Suppress platform-conditional unused
  variable/mut warnings in `rpc.rs`, `tools.rs`, `doctor.rs`, and
  `session_store_v2.rs` using targeted `#[cfg_attr(not(unix), ...)]` attributes.

### Dependencies

- Bump `sqlmodel-sqlite` and `sqlmodel-core` from 0.2.0 to 0.2.1.

---

## [Unreleased] (after v0.1.9)

Commits since v0.1.9 tag (2026-03-12) through 2026-03-21.

### New Model Definitions

- Add built-in entries for **GPT-5.2 Codex**, **Gemini 2.5 Pro CLI**, and **Gemini 3 Flash** ([`43ddc6f`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/43ddc6f0305fcc22dc574d90dc725572e00a9d29)).

### Auth & Configuration

- Support `$ENV:` prefix in `auth.json` so API keys can reference environment variables instead of storing secrets in plain text ([`266be4c`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/266be4c4774949bc707c2095e6d57ee36d6940dc)).
- Async Kimi OAuth flow, theme picker caching, session index offloading, and config error surfacing ([`943085f`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/943085f6fe3e1c6e5d2c89e5c8bc2e254c8a5bab)).
- Random-port OAuth callback server and viewport scroll clipping fix ([`bda35a4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/bda35a46ed328c58128fe8da4ed2b892e729822b)).
- Fix OAuth callback `redirect_uri` per RFC 6749 Section 4.1.3 ([`d264bb8`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d264bb8e31d5e04a89f20b606b7e9ca8ee2865d6), [`c44dfbd`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c44dfbd2f8e6e6e81f40acf44c98fbc0eeace0a4)).
- Fix config override package toggle persistence ([`8268a8c`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/8268a8c35825c85de24a2d4f1c6618a87efc9f19)).
- Deterministic scope update ordering in package toggle tests ([`73eb0b6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/73eb0b61123186cbf051f1fa4fd72de3dadf15dc)).

### Security & Reliability (fail-closed hardening)

- Fail closed on invalid extension manifests ([`028be33`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/028be3308e81ede7a793dbc98d1db26c2560b3e8), [`9bb1f8c`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9bb1f8c61df080d7dc59ca64d2f8474d79b286b4)).
- Fail closed on malformed package manifests ([`ebffa82`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ebffa82ff9378c7fac14d95c0c5f4e1f8d03d6da)).
- Fail closed on invalid hostcall reactor configs ([`7b0a0b6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7b0a0b67e67067061948f03b3d382f3fe199f3d6), [`3621449`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/3621449f0d5e1a35d0e64e5c53b7d9a2da2f6e2a)).
- Cap `randomBytes` native hostcall to prevent OOM DoS; use `sync_channel` for RPC stdout backpressure ([`c5afccf`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c5afccf553d4bc2ce1da6f93cb6100ecc58cb1d0)).
- Cap WASM `Vec` pre-allocation in `extract_bytes` to prevent OOM on large arrays ([`95d4128`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/95d4128d7a5887683e488d5a91a18d043095224c)).
- Share WASM virtual files via `Arc` and fix UTF-8 read truncation ([`61b400b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/61b400b9f86decc6b66a069dc8ecded87f712dba)).
- Prevent DoS vectors via unbounded thread creation and indefinite stream blocking ([`a7ecaa3`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/a7ecaa306caeeb7e4aff76a653c9ec7ee3ffbd59)).
- Remove implicit panics from lazy regex initialization and serialization unwraps ([`4c32edc`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/4c32edc6ebbe26ae4a8a5c1e1bead50fc9aa268b)).
- Reject non-regular-file paths in extension `fs_op_read` hostcall ([`a09f2a3`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/a09f2a31c81fa37e4e28f9f2b346674aa34f237e)).
- Normalize repository shorthands and suppress unsafe extension walks ([`53f80eb`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/53f80eb30bc56c93d02f83ebfb8c8ba2b3157473)).

### Session Management

- Prune stale session index rows when project directories disappear ([`d8bc4f4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d8bc4f44337ea00d8ec1bafef96472d43ca0704c)).
- Prune stale resume index rows and corrupt recents entries ([`1bd3887`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1bd38874596b4fb9bdba94425ce3f4b3f554a3d7), [`ddd006a`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ddd006a0e5a24b0e5c8ac3eb4a5babe03e56c91c)).
- Defer session picker prune on permission errors ([`e510294`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e510294541ad27b1c76c049e87a00081d2b1b2b2)).
- Harden `SessionStoreV2` newline-heal rebuild path ([`0ee28af`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0ee28af45a60ce72860200821bbccfa3fa5c2c88)).
- Harden session index and auth async flows ([`609ba33`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/609ba33ffeca4fda53faf5480b6444844996db7b)).
- Clear stale session index names ([`38a37d3`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/38a37d36f24fca78d96b6a0ab82f58a72a52419c)).
- Propagate read errors during JSONL session loading instead of silently skipping ([`a1c725c`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/a1c725c6bde6f4e1c4a2d90ed5a30e84b5d2f29a)).

### Extensions & RPC

- Refine extension JS bridge, RPC protocol, and tool dispatch ([`02b49de`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/02b49de3ae48c5cd2acf8df2a532aa49232dad53)).
- Resolve remaining O(N^2) string concatenations in extension polyfills and WASM memory cloning ([`ec1dfeb`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ec1dfeba2f0e22ef5dc2a549ee8dfcbd4f213fa7), [`b56b156`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b56b1565f3da8b85f5dc1aaa0b2cfb6d77c83b00)).
- Fix exec wrapper double-buffering that lost stdout/stderr on close ([`fc1f91f`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/fc1f91fd5bb51ef0c38e0e5cf35b4f7b99f10e3f)).
- Fix RPC extension precedence and queue mode propagation ([`af4f1a7`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/af4f1a78c853e3a0371a61d0c10f1715923c38aa), [`c1f97e6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c1f97e62e37cc53b06a6fd0b4a58ee00c6e27bd5)).
- Sync RPC session state with typed SDK ([`14736c1`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/14736c1a5fc222720f21825abb442553dcd3167b)).
- Expand extension stress testing, tool dispatch, and tree view ([`fcf99ca`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/fcf99cad08e3021c96998ded5d02be91e3e57565)).
- Skip empty extension runtime boot ([`4e70a65`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/4e70a65e3ba88fdb5cc6d69e23c9dc4de14f9d43)).

### Interactive TUI

- Allow empty keybinding overrides to unbind defaults ([`60d63a6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/60d63a678302e72a463f06e553e08987904312ab)).
- Refine keybinding dispatch and tool argument handling ([`d6fc889`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d6fc889114d0094b2a26d7638349a4a74fc2c0de)).

### HTTP & Networking

- Make chunked transfer-encoding and header parsing tolerant of bare LF line endings ([`d1e7166`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d1e71664fb5f1e58d73e1c9d4413a06a1a8d59b8)).
- Reject unsupported transfer-coding chains ([`184a2a6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/184a2a6e7c90e3b1c8afcbd36e58f5a5c07e6ea1)).
- Harden Transfer-Encoding aggregation and outbound header names ([`b613709`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b613709ff6a77b1d9f67f74e1bcb2b2b0e51e879), [`1df7610`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1df76106f2bd05e55d27555c5fc71b7d8c62ef6c)).
- Drop caller-supplied `Transfer-Encoding` header from outbound requests ([`b3625e2`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b3625e25db75e6e2e00e2adf4aba34cc0e39fa28)).
- Stream JSONL migration instead of `read_to_string` for lower peak memory ([`ed47943`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ed479435b42c64f59c5f1a5c6b44b8a0b84d57a0)).

### Providers

- Avoid duplicating first string stream delta ([`c354a0c`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c354a0ccf2b426139c0156ed273d966e1dfec2da)).
- Honor native adapter defaults and sync session connector channel ([`e65dcad`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e65dcadc6034d6b79d0bec4345fff6b39ec6c08b)).
- Expand provider module and e2e live test coverage ([`a5a27a4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/a5a27a43433cfcc8ca215bb9306490522cc4279c)).
- Normalize bare OpenAI/Cohere origins to `/v1` endpoints and always persist thinking level ([`7145c6e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7145c6eab3e3a7d99f1b036a6a349b5754da5c0b)).

### Tools

- Enable grep/find/ls by default and document 8 built-in tools ([`7fc5cc5`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7fc5cc52cceeaf2a56265d2f3b8f2bffc4316d2a)).
- Discard incomplete bash spill files ([`e8b94d3`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e8b94d31a5e36f09cc0fee58b1c3e8fa2a834f4c)).
- Clean up incomplete bash spill files ([`e8b81e4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e8b81e41db4b1f79b2bbe1c5ba95d77a88c83b80)).

### Performance

- Batch session entry inserts in chunks of 200 for SQLite ([`86368c2`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/86368c203f9f400d0ab7f217b99a9a0b641cf4a9)).
- Skip resolution when all resource categories disabled; deduplicate cached extension entries ([`996dcf3`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/996dcf3c63f0b6b0aa9d70e467b27b344d186119)).

### CLI & Build

- Embed changelog into binary ([`c3385cb`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c3385cb0eb87cdab45252be3156ae0f8607f8d03)).
- Harden ARM64 Linux release build against future regressions ([`aef5fb8`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/aef5fb8323bac64ede978fbccf9f7bcd08b54b97)).
- Fix SSE retry field parsing ([`f5457f6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f5457f6e38d6c2aa54f5166fcdf51adb0d0d3425)).

---

## [v0.1.9] -- 2026-03-12 -- **Release**

Tag: [`81bf62d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/81bf62d459e525c79bb180c618212e97a326a61d)

A reliability-focused release with deep hardening of the backpressure model,
HTTP RFC compliance, session lifecycle, and the asupersync runtime migration.

### Backpressure & Event Reliability

- Systematically prevent silent message drops under backpressure in the interactive event loop ([`3dcbf0a`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/3dcbf0a554c136372f76246b9f994350b238cedd)).
- Replace `try_send` with backpressure-aware enqueue for extension host action events ([`cc97fa5`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/cc97fa516390e831679430e0ba7a7a656fa96267)).
- Preserve async error events under backpressure ([`ab3ac63`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ab3ac63817dee4e54184dc2be0a79dbf6c2e1193)).
- Use guaranteed send for `UiShutdown` on bounded event channel ([`1d995da`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1d995dae22a196b4d48cf8317480cbf682997c51)).
- Send `UiShutdown` event to unblock async bridge after TUI exits ([`bc645f0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/bc645f03b58cb0b9a35e5b7b6dd3cec8f3987e0a)).

### HTTP Protocol Compliance

- Validate `Content-Length` headers and reject malformed or conflicting values ([`c25efc6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c25efc65d9e4b01bb70ed8a8fd2c3674f85b630c)).
- Handle coalesced `Content-Length` headers per RFC 9110 ([`4dbd0d4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/4dbd0d43de5457de62a022db1937d869eb800643)).
- Treat 1xx/204/205/304 responses as empty-body per RFC 9110 ([`6e6c123`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6e6c12344fd00f9313c7ae537f670d07ccecf243)).
- Add `write_all_with_retry` to handle transient `Ok(0)` from TLS transports ([`7722a14`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7722a148d471003863ee3b9049dfa7e3c26d9df5)).
- Flush TLS write buffer on zero-byte retry ([`8dcf945`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/8dcf9458e6bc0dd9fd02b1ef9a1bbd777c2ad51d)).

### Asupersync Runtime Migration

- Migrate compaction worker from std threads to asupersync runtime ([`009c97b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/009c97ba7d0c1b2c1e90e3c76b0f8b6aa0b93d16)).
- Migrate compaction worker to externally-injected runtime handles ([`95081cd`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/95081cdd0b89b3bab46e68b3f7e80b8d4a3f5ece)).
- Propagate asupersync `Cx` through RPC, agent, interactive, and session layers ([`ae91ad9`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ae91ad9aafc18a8e4d12c6baa38b0da48a8c63f2)).
- Migrate Session save-path metadata to asupersync async filesystem ([`8179452`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/81794526d84aa96b2f3c8d74d8ef28e4989f5b08)).
- Migrate GrepTool `fs::metadata` to asupersync async filesystem ([`2a36d88`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2a36d882a70ffd7f1a3b14a8c9ef66d27f10a98d)).
- Add binary body support to fetch shim ([`2edd6c8`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2edd6c84ac29dca4e9dc2ca019dfafc8b2ee9f9c)).

### Session & Persistence

- V2 sidecar staleness detection with JSONL rehydration fallback and cross-format chain hash verification ([`7d0cc00`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7d0cc000d0bbb1e9e34c7de3cc0a87e68d5c34fc)).
- Atomic sidecar rebuild with staging/backup swap and trash-based deletion ([`e578369`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e5783692e4c3fbbf96b0a0e547a8edee71f12eac)).
- Honor SQLite WAL sidecars in metadata and deletion ([`5239849`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/5239849cc3834a3d15917bc7de0862e2d4a5a15c)).
- Unify file stat logic through WAL-aware `session_file_stats` helper ([`4806396`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/4806396c3d5fb5d2c0bce3d3b2b45e7f22a3af5d)).
- Session health validation and extension index NPM package name preservation ([`f9731cc`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f9731ccc6ad43fa0987ca476c44c4f8e1d3c7be0)).
- Skip re-parsing unchanged session files in session picker ([`6e8b817`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6e8b817e5f34a17145fccef45e15f9d83baa8c8e)).
- Harden auth migration for malformed entries and fix config path fallback ([`ae105be`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ae105be3f1e2933192644de1047980d3e2b2b530)).

### Interactive TUI

- Handle agent-busy state gracefully in tree navigation and branch picker ([`66e2c89`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/66e2c89b447f986eaccf295fa3a25dfc3b845ae6)).
- Handle busy session locks correctly in branch navigation UI ([`36640ec`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/36640ec0fb19d7083f04dd0788cd92965f6697de)).
- Consolidate interactive model-switching into `switch_active_model` with thinking-level clamping ([`2614d57`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2614d57c5b1c6b0b2a0a9e0bafa076c1d9e7c14e)).
- Atomicize model/thinking-level management with session header sync and deduplication ([`720dc56`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/720dc56a10b4a74dac07dec8e05f0e0f9d07d94e)).
- Fix thinking-level fallback on header-less sessions and model-switch gating ([`790a362`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/790a3626f33a26caf0ffbfaf2b4abb5b9e558a2a)).
- Scope tmux mouse-wheel override to current pane, traverse parent dirs for git HEAD ([`60fe95e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/60fe95eef57e6ed6eb4fa8a1e7ccc2eb8dea04e6)).
- Correct tmux wheel binding save/restore and reduce mouse event noise ([`72a1082`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/72a10823e27faa3de0b1e5add3c49c08e08cbefc)).

### Extensions & Security

- Scope extension filesystem access by extension ID and harden path traversal controls ([`4d6ab94`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/4d6ab94a2e47a09b9a77a2b55a6c42e76f3f2ccb)).
- Heuristic token fallback, module path traversal guard, and config-driven queue modes ([`77a44af`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/77a44af417437ea72284862a05ae0adf523e2c86)).
- Preserve runtime IDs for permission cache ([`08922e4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/08922e45d9a0de37c33dd9c40cfea8cae4fea18c)).
- Use explicit permissions path, add `empty_at` fallback constructor ([`670c935`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/670c9351bfbf5e9c73b5a2afa9f8c05bfcc68ce1)).
- Extract `safe_canonicalize` to deduplicate path validation ([`6cd8211`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6cd82114a5fe0f73c79cb5f97e424fd8f1c60e9e)).
- Replace hand-rolled semver parser with `semver` crate for correct pre-release ordering ([`add7336`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/add73369fa65d5e4bf2e76f15d3abf7c1c78a825), [`cf729a2`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/cf729a26e5e6f71a7e2f1a4c83b2a1a5e02d3e1b)).
- Preserve exact bare version constraints in extensions ([`90f60c5`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/90f60c53c5a36e0e9b02dc4d1f0eaa0cdcd52c47)).

### VCR / Replay Testing

- Redact normalized text request bodies and single-pair sensitive form bodies in VCR cassettes ([`ae24ad4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ae24ad4ce0fc44c85b67a6f3e93b9e6d64af8dc1), [`7d929dd`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7d929dd4e4b9bff4d2f71a40d6d9e30ef20f6ed8)).
- Recover poisoned env override lookups and distinguish absent vs explicitly-unset overrides ([`babd3cd`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/babd3cde32cd38a9a09d5bbcbb1ebab3c0a4cace), [`421ad64`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/421ad641fb3fc6d1e17eb3e0aed6f7d8e1d20bc8)).
- Fail closed on zero-baseline telemetry in replay ([`eae5a87`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/eae5a877a3ec1c14aeda26e8f91ac72c91cb8a8d)).
- Report schema mismatches during comparison ([`52527d0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/52527d08e62e7abe0dbb7e3f64f8e993bcade985)).
- Scope SSE buffer guard to retained tail ([`3f6ebe0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/3f6ebe0c32aeab8be4ff45b2e8ebf3d0f3e8c53b)).

### Providers

- Preserve decorated URL normalization ([`6ebfef8`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6ebfef871e35ad0233b059407836a207ac0fbb48)).
- Extension session with compaction state, Unknown credential variant, URL origin validation, and tilde fence support ([`89c92cc`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/89c92ccbf4aa8fa7abaec99a823d179323229255)).
- Harden extension popularity, file tools, and JS-to-JSON conversion ([`f29ae31`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f29ae315fd3d89d267e92b153d6644ecc7829ae8)).
- Normalize bare official OpenAI/Cohere origins to `/v1` endpoints ([`7145c6e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7145c6eab3e3a7d99f1b036a6a349b5754da5c0b)).

### Permissions & Configuration

- Use `BTreeMap` for `PermissionsFile` deserialization for deterministic JSON diffs ([`cbc94ca`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/cbc94ca5d6d0f20f8dc2d4f0e0baf0aab2feece7)).
- Stabilize JSON serialization order for deterministic diffs ([`3537b9c`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/3537b9cf1b6e94ee2c50d5a54a99c5e4df5c3be4)).
- Add schema version validation and proper timestamp-aware expiry checking ([`42b2c7d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/42b2c7d9b2eb5fd06e2e00d0daee3f1b0ad4f3a7)).

### CI / Build

- Use `macos-15-intel` runner for x86_64 Darwin release builds ([`11c8e6a`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/11c8e6aea625f9cf04dbe1c47257f61f89392b0b)).
- Extract `drain_bash_output()` with selective cancellation semantics ([`9efb65e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9efb65eee42fe7e4c31b30e0b3a41282b5e0f3b4)).

---

## [v0.1.8] -- 2026-02-28 -- **Release**

Tag: [`ae35bfe`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ae35bfe6b3de85c28c80ef3e6998fd02c6ddaca5)

Major feature release introducing the HashlineEditTool, image tool results for
more providers, deep security hardening, and dozens of reliability fixes across
the agent, streaming, and session subsystems.

### New Tools

- **HashlineEditTool**: line-addressed file editing tool that supports edits by hashline reference, reducing ambiguity in multi-edit sessions ([`0b1baad`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0b1baada2ba62c1e9cf07cf7d981f3a5ba9cb30c)).
- Enable `hashline_edit` in the default tool set and add system prompt guidelines ([`c947acc`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c947accc9adbf249ab62119edbdb64f04fc346b5), [`332d1e0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/332d1e068548cbbf9ee29e7d4d841e8254262c40)).
- Add hashline output mode to GrepTool ([`72d8125`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/72d8125dd7ff71b0314d879df56df3a0ba1511d3)).
- Merge overlapping context windows in GrepTool output ([`f68fb76`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f68fb767ce0dcf2f32962dcf6cba9a84b61fb94a)).

### Provider Improvements

- Support image content in tool results for Azure and Bedrock providers ([`35ed28b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/35ed28ba7299550799511caf9a6cd97151c59e24)).
- Accumulate streaming tool call deltas instead of overwriting ([`3df7373`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/3df7373cbf102b1f53aaf9cd86435c83b22ea6fd)).
- Per-model reasoning detection for Claude 3 Sonnet/Opus/Haiku, DeepSeek, Mistral, Llama, Gemini variants, and QWQ ([`0189ed4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0189ed48a7c85e05fc3e3dd65d0b59a69a6c03d0), [`06595fe`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/06595fea0d81e54aebc9ed69e8d0e6c1a35b3fcf), [`e382c78`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e382c78a48a26e69c0ccb17a0ea8bc72cb78b993)).
- Consolidate reasoning detection into `model_is_reasoning` ([`b88817b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b88817ba73e6fa9c6908da9d781efe66840f65b2)).
- Canonical provider preference and per-model reasoning detection ([`f799a7b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f799a7b1dda4e07e5b27f3a9f0e3e84c86a7f5fd)).
- Add `WriteZero` retry to Anthropic provider and reduce idle worker threads ([`012f0f6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/012f0f67e36a1037816c8f220d253c76bb0a5b52)).
- Include response data in Bedrock/JSON parse error messages ([`e224d5d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e224d5d75b1b00c3e7f0b4eb64f22eb1db3aaef0), [`e8321b7`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e8321b7374abb07fae38df8e51fbc5e68e69aab4)).
- Populate error message metadata and include thinking in response detection ([`5834f24`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/5834f24ea2b524acbeddc56520f522234cab485a)).

### Security Hardening

- Set `0o600` permissions on migrated `auth.json` and session files; shared file locks for auth reads ([`4dafcd9`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/4dafcd9565e466d044e9d16b6bdd7f8d0b285842), [`6ec4ac2`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6ec4ac22f3b911a8488172952a506cdf901adb73)).
- Prevent zero-filled output on `getrandom` failure in crypto shim ([`96f8187`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/96f818729009493c2fcb8fbcd5d52cbcf0c43fb4)).
- Canonicalize extension read roots before path comparison ([`6e65575`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6e6557522c4545ef92e3434654aad16930c73844)).
- Block extension `fs_write` outside workspace root (adversarial gap G2) ([`d408bd0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d408bd079fc3f682fd225c49ace95fbc1cb5cfc9)).
- Close monorepo escape path traversal bypass ([`c84feac`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c84feacbc74d3312d1b1110226cf421845d83518)).
- Harden JS extension module resolution with fail-closed empty-roots and canonicalized escape detection ([`0f0a899`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0f0a8992bf72f32eaea295ce71b0f5a071445a5d)).
- Cap all subprocess pipe reads to `READ_TOOL_MAX_BYTES` to prevent OOM ([`617f571`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/617f571aae11541effbafca5f9ff4869c8fcd85e)).
- Harden JS array limits, process cleanup, mutex recovery, and oscillation guard ([`42a9174`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/42a9174d9d786ec91d669db72f9b1f1bea0ce1e9)).

### Agent & Interactive

- Race tool execution against abort signal for prompt cancellation ([`bf77ad6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/bf77ad6fe9887368dddb045502c355a4fd9835c2)).
- Prevent context duplication on API retry; strip dangling tool calls on error ([`4a11c20`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/4a11c2091de468df9562476e01795bc75ea28d7d)).
- Emit `TurnEnd` events on error paths; enforce write access in `mkdtempSync` ([`25cd30a`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/25cd30a3ca5822480cca5e8b65a621e85fcc606a)).
- Graceful error recovery during stream event processing ([`888c614`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/888c6144d2e2cc11ba9b6d77c0d9a09455b34bd5)).
- Fix slash menu pre-selection and multi-line input overflow ([`32fce5e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/32fce5e151bc7b90d3110f1623f96a7bfc0978f7)).
- Add `--hide-cwd-in-prompt` flag ([`37f8361`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/37f83618ccaf3e5c35ff3b5c3ed60eee2c5e2896)).

### Session Management

- Delete sidecar directory when trashing session files ([`efed69b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/efed69ba916003081c126253ede607a2505455e8)).
- Gracefully handle missing `pi_session_meta` table; reject directory paths in file tool ([`75987eb`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/75987eb5771701de6892edf3d7f08c535b93db5d)).
- Move index snapshot writes to background thread ([`d3dad76`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d3dad76300d521ae915aa2f85111712f5ee898ec)).
- Always break bash RPC loop after kill; restrict session store truncation to last segment only ([`1bf7b3d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1bf7b3df301a0ccb88e3ba9d925128435b7ed446)).

### Tools

- Add `find_rg_binary` helper and respect workspace `.gitignore` in grep/find ([`12cce2e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/12cce2ed517093932d1c2627b03d006c673a83c2)).
- Use `subarray` for `Buffer.slice` and `getrandom` for crypto randomness in shims ([`6cdfbbe`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6cdfbbe1bd56bd7185b7ddab7dc8452c3a0791ee)).
- Correct CRLF normalization and between-changes diff context ([`50c9e10`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/50c9e108b469ca962bc52034f797bbff997928f9)).
- Replace unbounded file read with size-limited read in EditTool ([`fa50f24`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/fa50f249bd65a4e1b0b9c2b5d5aae79ebbf2e6ac)).
- Canonicalize file paths in EditTool/WriteTool and harden GrepTool match iteration ([`e4426bd`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e4426bd9e81f72fd5b5a8b21b89d97c09d5a9fb1)).
- Guard ReadTool image scaling against division-by-zero and simplify line counting ([`cf69a47`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/cf69a474f2bb9f7a9e4c5753fc94a4c2ce0547b3)).
- Rewrite `split_diff_prefix` with explicit byte-walking parser ([`d80d5b4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d80d5b4f44bc7eb1ba390a6c4320f15cc66eef5e)).
- CRLF idempotency bug, redundant counter, div-by-zero guard, `kill()` clarity ([`ba6df5e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ba6df5e9e22e0b0e0f1b4bd8fc17574b3c9d74e4)).

### HTTP & Streaming

- Handle transient `WriteZero` errors in SSE streaming gracefully (closes #12) ([`5360d79`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/5360d79897d1c486244375eecb8f79f065457faa)).
- Handle EINTR across all streaming read loops ([`b2e7150`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b2e715038d04cd3bd638f68d3fb67e3c8b51b513)).
- Clamp HTTP buffer consume to bounds ([`fa66d94`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/fa66d9473ccc4ba57fb269b3788dc7372294d2c0)).
- Add `sync_all()` before atomic renames for crash safety ([`eaa63b3`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/eaa63b3c28913cd692818a79645c51a1d3888669)).

### Performance

- Preserve string buffer capacity by replacing `mem::take` with `clone+clear` ([`2927bbd`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2927bbd0cd4ff0f441a03dfa861717877395d6dc)).

### CI

- Split clippy into per-target-kind gates to avoid rch timeout ([`d12a83a`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d12a83ae8cddb44137e90000f852e21e40cea7e4)).
- Harden proposal validation paths, file ref quoting, and tree selection arithmetic ([`c603f8f`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c603f8f142cc3ae2abce09e037bcafd2dea3920a)).

---

## [v0.1.7] -- 2026-02-22 -- **Draft**

Tag: [`5bffab9`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/5bffab9e715fcaa4ec2053b21c2da3e7b8db7e50)

A stabilization release focused on streaming renderer performance, session
index optimization, and CI/build reliability. Draft release (no published
binaries).

### Streaming & Rendering

- Optimize streaming markdown rendering with intelligent format detection ([`57fe905`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/57fe905a94a2ca378f4d8e81ba9b380effafdfc5)).
- Add streaming markdown fence stabilization for live rendering ([`8903571`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/8903571dca2cce22609f1b21ac59ab6235c69d36)).
- Optimize streaming renderer hot path and session serialization ([`c5d8ae6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c5d8ae6e56e18ef7f32a85d598dd8486c1dbf5a4)).

### Session

- Add best-effort session index snapshot update helper ([`a5c86f6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/a5c86f6b1d733919d38b0d7fe8629beb7e1e8781)).
- Optimize session index snapshot update with borrowed parameters ([`c0e86a8`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c0e86a83cde988a28a563a041698db5d8a47146b)).

### Agent Core

- Harden agent dispatch, SSE streaming, provider selection, and risk scoring ([`0513a80`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0513a805dc496ce892d8f4f4389f261f74fa6244)).
- Harden abort handling, UTF-8 safety, IO guards, and extension streaming ([`ee12566`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ee12566c698f13f75fafcf3995b0aa19a3eebb50)).
- Remove local `charmed-bubbletea` patch that breaks CI builds ([`9673414`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9673414da3ac904aac69e9e5d21662d1c0c8f5c8)).

### Installer

- Prevent `PROXY_ARGS` unbound variable error on bash < 4.4 ([`f9f1c3d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f9f1c3d36eb0cdb68fa8516ab561f532a78edcc4)).

### CI & Packaging

- Repair release workflow: stub missing submodule, use ARM macOS runner ([`3357e30`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/3357e3067e9a286c9926c1bb8e785a8f7e397f38)).
- Include `docs/wit/extension.wit` in crate package ([`5bffab9`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/5bffab9e715fcaa4ec2053b21c2da3e7b8db7e50)).

---

## [v0.1.6] -- 2026-02-21 -- **Release**

Tag: [`9dd3b3b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9dd3b3b4cd2031e4cc9d9238e33d9fe76f326d9a)

Hotfix release addressing an OpenAI provider lifetime issue.

- Fix OpenAI lifetime issue that prevented streaming completion ([`9dd3b3b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9dd3b3b4cd2031e4cc9d9238e33d9fe76f326d9a)).

---

## [v0.1.5] -- 2026-02-20 -- **Tag-only**

Tag: [`c22199d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c22199d0c8dc0f204ef1ff38f68d8507237cbfa4)

Performance-focused release with allocation reduction, UI streaming overhaul,
and critical deadlock/memory-leak fixes. No GitHub Release was published.

### Performance

- Eliminate unnecessary heap allocations across providers, session store, and diff generation ([`606fccb`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/606fccb41b6c2eb4bae3835c3e8270887ef7591c)).
- Eliminate redundant deep clones in agent loop and provider streams ([`e9c108c`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e9c108ca169f59bb5a298ecdae9f2db8c6772a6e)).
- Eliminate intermediate allocations in resource loading ([`6b7caaf`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6b7caaf38582a4b1ea1ed6d1f7f7899ac88ae487)).
- Reduce allocations across agent core, model catalog, and tool output paths ([`96fec6d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/96fec6d4379efb5b9590f7d3cae2523adff48249)).
- Fix message ordering in agent loop and pre-allocate session vectors ([`2831682`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/283168272500fe945becf7cfec9281891add32d2)).

### New Features

- Synchronous package resource resolution for config fast paths ([`695ad17`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/695ad17e19b8d35c63eb5a280c623207dc24dd9d)).
- Fast-path `config --show` and `--json` output when no packages installed ([`829dcbc`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/829dcbc3470967d823d383a2c2b40355d826a3e5)).

### Stability Fixes

- Fix potential deadlock: drop mutex guard before async channel send ([`0211bbd`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0211bbda0534425a013d3a7e5de40e5b16a95c96)).
- Eliminate memory leak in Azure provider role name handling ([`7216f86`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7216f865c4d6caf0a37dfff6f998c091f7f4d08e)).
- Fix scheduler `has_pending` false positive and clean up session parsing ([`f176d20`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f176d20a4b5b58db7eeb08bdc23b9a8482e31b94)).

### UI

- Overhaul UI streaming pipeline to eliminate flicker and improve responsiveness ([`9ff9de8`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9ff9de8c336ac80f5252a9709a7717519ab282db)).
- Harden streaming UI paths and reduce model-list churn ([`8ae9022`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/8ae9022fe89f4f3410b2de348ef36cc446d803a4)).

### Security

- Prevent XML injection in file tag name attributes ([`e9623a0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e9623a0ff93243b0e4659c6b95cf1a3b3caf3524)).

---

## [v0.1.4] -- 2026-02-20 -- **Release**

Tag: [`12b2e6e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/12b2e6ed26d63d4ccc5df973216aa0b6870aa492)

Major security hardening release with path traversal prevention, command
obfuscation normalization, OOM guards, and a complete overhaul of the hostcall
scheduler. Also introduces zero-copy OpenAI serialization and multi-source
message fetchers.

### Security

- **Path traversal prevention**: `safe_canonicalize()` handles non-existent paths via logical normalization with symlink-aware ancestor resolution; module resolution enforces scope monotonicity within extension roots ([`d1982f3`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d1982f36545de4541d8c5195f7198b6865f22808)).
- **Command obfuscation normalization**: new `normalize_command_for_classification()` strips shell obfuscation techniques (`${ifs}`, backslash-escaped whitespace) before dangerous command classification ([`d1982f3`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d1982f36545de4541d8c5195f7198b6865f22808)).
- **OOM guards**: depth limits on recursive JSON hashing (128), `MAX_MODULE_SOURCE_BYTES` (1 GB), `MAX_JOBS_PER_TICK` (10,000), SSE buffer limits (10 MB total, 100 MB per-event) ([`0e17d52`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0e17d5260a71028e598618288c0d5e94d3362c6d)).
- **Fast-lane policy enforcement**: extension dispatcher fast-lane now runs capability policy checks before executing hostcalls ([`d1982f3`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d1982f36545de4541d8c5195f7198b6865f22808)).
- **Atomic file permissions**: auth storage and Anthropic device ID files use `OpenOptions::mode(0o600)` instead of post-hoc `chmod` ([`d1982f3`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d1982f36545de4541d8c5195f7198b6865f22808)).

### Provider Improvements

- **Zero-copy OpenAI serialization**: request types use lifetime-parameterized borrows instead of owned `String`s ([`f518bb0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f518bb07585a027bd52b96702e40ca40fc28105b)).
- **Empty base URL handling**: all `normalize_*_base` functions now return canonical defaults for empty/whitespace input ([`f518bb0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f518bb07585a027bd52b96702e40ca40fc28105b)).
- **Gemini/Vertex robustness**: unknown part types (executableCode, etc.) silently skipped; `ThinkingEnd` events emitted for open thinking blocks ([`f518bb0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f518bb07585a027bd52b96702e40ca40fc28105b)).

### Agent Loop & RPC

- **Multi-source message fetchers**: steering and follow-up fetchers are now `Vec`-based with additive registration, enabling RPC + extensions to both queue messages ([`355d7e9`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/355d7e9dc5c2db35f309b109dd1a1e6cbdb39408)).
- **Queue bounds**: `MAX_RPC_PENDING_MESSAGES` (128), `MAX_UI_PENDING_REQUESTS` (64) prevent OOM ([`355d7e9`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/355d7e9dc5c2db35f309b109dd1a1e6cbdb39408)).
- **Error persistence fix**: `max_tool_iterations` error now synced to in-memory transcript ([`355d7e9`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/355d7e9dc5c2db35f309b109dd1a1e6cbdb39408)).

### Session Persistence

- **Batched index updates**: group by `sessions_root` for amortized DB access ([`1df017d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1df017dbec80dcbc6baa2fed279c7179750343ab)).
- **`RawValue` frames**: session store v2 uses `Box<RawValue>` to avoid re-serializing payloads ([`1df017d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1df017dbec80dcbc6baa2fed279c7179750343ab)).
- **Partial hydration tracking**: `v2_message_count_offset` for tail-mode session loading ([`1df017d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1df017dbec80dcbc6baa2fed279c7179750343ab)).

### Tools

- **Correct truncation semantics**: trailing newline no longer inflates line count ([`d86e144`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d86e1440317181869639f87450befeda92371ad6)).
- **DoS guard**: `BASH_FILE_LIMIT_BYTES` (100 MB) prevents unbounded output reads ([`d86e144`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d86e1440317181869639f87450befeda92371ad6)).

### Hostcall System

- **Log-sinking batch planner**: preserves global request ordering with log-call buffering ([`9792cf6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9792cf6fa209d3364ee437e836090e7ee1fa5e1e)).
- **Generation-keyed ghost cache**: `O(log n)` ghost operations replacing `O(n)` `VecDeque` scans ([`9792cf6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9792cf6fa209d3364ee437e836090e7ee1fa5e1e)).
- **FIFO scheduler**: `VecDeque` replaces `BinaryHeap` for monotone-sequence macrotask queue ([`9792cf6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9792cf6fa209d3364ee437e836090e7ee1fa5e1e)).

### Installer

- Remove auto-hook installation; add idempotent removal of installer-managed hook entries from prior versions ([`d2ffdbb`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d2ffdbb6d215eefc7b4c2a9a2ca55ba4e7dc557f)).
- Bound network fetch latency during post-install steps ([`c7a3b2b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/c7a3b2bb38c13e5daf18675653211af6a4fff5c7)).

### Other

- Extension events use camelCase serialization matching TypeScript wire format ([`0e17d52`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0e17d5260a71028e598618288c0d5e94d3362c6d)).
- Doctor checks for `rg` and `fd`/`fdfind` dependencies ([`0e17d52`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0e17d5260a71028e598618288c0d5e94d3362c6d)).
- Gist URL parser rejects profile links and non-canonical paths ([`0e17d52`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0e17d5260a71028e598618288c0d5e94d3362c6d)).
- TUI markup parser rewritten with explicit state machine ([`0e17d52`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0e17d5260a71028e598618288c0d5e94d3362c6d)).
- Explicitly shut down extension runtimes before session drop to prevent QuickJS GC assertion ([`fa49f58`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/fa49f5826a319a0ffeca1677b3f71cc781c3da60)).
- 9 new regression tests covering security fixes and edge cases ([`8b1db8a`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/8b1db8aba18fdf54f41581c152f7b61eaa97ae82)).

---

## [v0.1.3] -- 2026-02-19 -- **Release**

Tag: [`6637f26`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6637f266e5fb2463d8ca9f11dd426a1644c85dbb)

Re-enables the dual JS/TS + native-Rust extension runtime, introduces
argument-aware runtime risk scoring with heredoc AST analysis, and adds a
live-provider extension validation tool.

### Extension Runtime

- Re-enable JS/TS extension runtime alongside native-Rust descriptors, restoring the dual-runtime model ([`ee78a58`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ee78a581d632de533f5da8bfcc3472c45db96e13)).
- Recognize JS/TS files as valid extension entrypoints in the package manager ([`e9f3c9e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/e9f3c9ea2555034a0ee2588e962b462dfeb7a94c)).

### Security

- **Argument-aware runtime risk scoring** with DCG integration and heredoc AST analysis via `ast-grep` ([`ad26a4f`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/ad26a4f9292cc40c61db38604f5db197b5f5eea5)).

### Testing & Validation

- Add `ext_release_binary_e2e` tool for live-provider extension validation against real (non-mocked) provider responses ([`409742e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/409742e56c5a29bfde3e40c833f5c24d059e3d7b)).
- Harden release-binary extension harness for OAuth-first auth and stable capture ([`2b41b09`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2b41b096e6042d246de882e086628a32d5d26eba)).
- Overhaul scenario harness with setup merging, shared context, and parity improvements ([`93ac8d9`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/93ac8d9f5875635bae10ebc38b76385b2c2abb9c)).
- Add `normalize_anthropic_base` unit tests and proptest ([`374f8e6`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/374f8e6a67936ce9b267d1f22098f3338133fa58)).

### Models & HTTP

- Add `codex-spark` registry entry and `xhigh` thinking support ([`cef709c`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/cef709cc7e5a91fc4787bcf1ab362e3a2c677067)).
- Make default request timeout env-configurable with explicit no-timeout mode ([`74e8f1f`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/74e8f1f1c8701aaf32927c579aa6945d4f0c0fd6)).

---

## [v0.1.2] -- 2026-02-18 -- **Release**

Tag: [`27bdebc`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/27bdebc43406046e37e705ce9a35f1bceae96e7b)

Focused on OpenAI Codex provider correctness and a comprehensive credential
resolution overhaul adding OAuth support for multiple providers.

### OpenAI Codex Provider

- Add all required Codex API fields (`instructions`, `store`, `tool_choice`, `parallel_tool_calls`, `text.verbosity`, `include`, `reasoning`) ([`0485fb4`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/0485fb4b04fd7f0a64d08b0cf9a1b90a91e40cde)).
- Send system prompt as top-level `instructions` field ([`2a56374`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2a563748f9f5bb76f1e6ebc0bd2fe3b9e3fec4e8)).
- Skip `max_output_tokens` (unsupported by Codex API), use actual thinking level for `reasoning.effort` ([`1d7610b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/1d7610b0c69a41a08a973ea6cc4c7af3f2b4c7d3)).
- Tolerate missing `Content-Type` header in streaming response ([`27bdebc`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/27bdebc43406046e37e705ce9a35f1bceae96e7b)).

### Auth & Provider Overhaul

- Case-insensitive provider matching across all provider lookups ([`8671312`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/8671312a85cd78a01e28fb3a6c3fce58b04dff2a)).
- Native OAuth support for OpenAI Codex, Google Gemini CLI, and Google Antigravity ([`14e5016`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/14e5016d3c00ceb02a6a2e46c2dae78e5cdc0c62)).
- Kimi Code OAuth support and credential resolution overhaul ([`8671312`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/8671312a85cd78a01e28fb3a6c3fce58b04dff2a)).
- Convenience aliases for Kimi, Vercel, and Azure providers ([`2581af0`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/2581af0e25a58caee4c5ca7ee5c22f5c7b14784e)).
- OAuth CSRF validation, bearer token marking, gcloud project discovery, and Windows home directory support ([`63265e5`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/63265e5de1eab07a17b1ad98dc78c4de4e76b4de)).
- Anthropic base URL normalization and OAuth bearer lane ([`efba9c8`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/efba9c8311eca10fe70a5c5e8e80bf8a0c3c8ab4)).
- Keyless model support for models that do not require configured credentials ([`705f692`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/705f6929b38f6c0c3a5a8c55aeb66b6c77fde8e8)).
- Filter `/model` overlay to show only credential-configured providers ([`9e350a5`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/9e350a53eb73b6fadf5a75b23b69c2a07855ce4c)).

### Installer

- Add offline tarball mode, proxy support, and agent hook management ([`be404aa`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/be404aa4e7d6de60805f8bb8ba82e95e47d92f65)).
- Reorder download candidates, suppress 404 noise ([`6025912`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/60259125dbc07e4df3fd5e37fbe0fcaf16d7f44a)).
- Handle missing SHA256SUMS and prioritize archive candidates ([`7cc84de`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7cc84de8fe0cf86d31c7a4e0e3fb11e4d39d3f6c)).

---

## [v0.1.0] -- 2026-02-17 -- **Tag-only**

Tag: [`f8980ad`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/f8980ad6c92bc5daeeb534d25d7ae0653db19101)

First tagged milestone. The complete from-scratch Rust port of
[Pi Agent](https://github.com/badlogic/pi) by Mario Zechner, built on
[asupersync](https://github.com/Dicklesworthstone/asupersync) and
[rich_rust](https://github.com/Dicklesworthstone/rich_rust). No GitHub Release
was published for this tag.

### Core Architecture

- Single static binary, no Node/Bun runtime dependency.
- Built on `asupersync` structured concurrency runtime with HTTP/TLS and `Cx`-based capability contexts.
- Terminal UI powered by `rich_rust` (Rust port of Python Rich) with markup syntax, tables, panels, and progress bars.

### Agent & Providers

- Full agent loop with streaming token output, extended thinking support, and conversation branching.
- Anthropic, OpenAI Chat Completions, Azure, Bedrock, Gemini/Vertex, Cohere, Kimi, and Ollama provider implementations.
- Custom SSE parser with UTF-8 tail handling, scanned-byte tracking, and chunk boundary normalization.

### Tools (7 built-in)

- `read` -- file contents and image reading with automatic resizing.
- `write` -- file creation and overwrite.
- `edit` -- surgical string replacement.
- `bash` -- shell command execution with process tree management and timeout.
- `grep` -- content search with context lines.
- `find` -- file discovery by pattern.
- `ls` -- directory listing.
- All tools include automatic truncation (2000 lines / 50 KB) and detailed metadata.

### Session Management

- JSONL-based session persistence with conversation branching and tree visualization.
- Session picker with resume, recent session tracking, and project-scoped sessions.
- Model/thinking level change tracking within sessions.

### Extensions

- QuickJS-based JS/TS extension runtime (no Node or Bun required).
- Native-Rust descriptor runtime for `*.native.json` extensions.
- Node API shims for `fs`, `path`, `os`, `crypto`, `child_process`, `url`, and more.
- Capability-gated hostcall connectors (`tool`/`exec`/`http`/`session`/`ui`/`events`).
- Command-level exec mediation blocking dangerous shell signatures before spawn.
- Trust-state lifecycle (`pending`/`acknowledged`/`trusted`/`killed`) with kill-switch audit logs.
- Hostcall reactor mesh with deterministic shard routing and bounded queue backpressure.
- Sub-100 ms cold load (P95), sub-1 ms warm load (P99).
- 224-entry extension catalog with per-extension conformance status.

### Interactive TUI

- Multi-line text editor with history and scrollable conversation viewport.
- Model selector (`Ctrl+L`), scoped model cycling (`Ctrl+P`/`Ctrl+Shift+P`).
- Session branch navigator (`/tree`).
- Real-time token/cost tracking.
- Context-aware autocomplete for `@` file references and `/` slash commands with fuzzy scoring.
- Login/logout slash commands.

### Three Execution Modes

- **Interactive** (`pi`) -- full TUI with streaming, tools, session branching.
- **Print** (`pi -p "..."`) -- single response to stdout, scriptable.
- **RPC** (`pi --mode rpc`) -- line-delimited JSON protocol for IDE integration.

### Performance Foundation

- Allocation-free hostcall dispatch and zero-copy tool execution.
- Fast-path bypass for io_uring and allocation-free shadow sampling.
- Enum-based session hostcall dispatch replacing string matching.
- Session save hotpath optimization and tree traversal for large sessions.
- NUMA-aware slab pool and replay trace recording to hostcall reactor.
- Extension runtime from QuickJS/JS migrated to native Rust during this cycle.

### CI & Quality

- CI with clippy, rustfmt, test, and benchmark gates.
- Release workflow for Linux (x86_64, aarch64), macOS (x86_64, aarch64), and Windows targets.
- Conformance test suite with 224/224 vendored extension scenarios.
- FrankenNode compatibility test harness for Node.js detection and Bun shim rejection.
- Benchmark comparison reports against legacy TypeScript implementation.

### Installer

- `curl | bash` installer with platform detection, SHA256 verification, and `legacy-pi` alias creation.
- Session migration command and credential pruning.
- Clipboard via `arboard` and Copilot/GitLab OAuth providers.

---

## Pre-v0.1.0 (2026-02-02 -- 2026-02-17)

Initial development from first commit ([`37b6c7b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/37b6c7b0e95912828da53024f53e70942474aa8b))
through to the v0.1.0 tag. This period covers the entire from-scratch port
including core architecture, all providers, the extension system, the
interactive TUI, and the benchmark/conformance infrastructure.

Key early commits:

- Initialize Rust port project with guidelines and legacy code ([`37b6c7b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/37b6c7b0e95912828da53024f53e70942474aa8b)).
- Implement core Rust port foundation ([`53a8f7d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/53a8f7d791e7cbbd489c73e1d541c20ffa0fc504)).
- Add SSE parser and fix compilation ([`36fcd89`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/36fcd89dd4092f6681c22db7f3e2f1b5cd39a75c)).
- Integrate rich_rust for terminal UI ([`149e54e`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/149e54eda1436765c61a43299b117a60a656c224)).
- Implement OpenAI Chat Completions provider ([`6dd3d70`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/6dd3d705b82306ccc9f69196b4902f35e34f9e1a)).
- Complete pi_agent_rust MVP with session picker and test fixes ([`a72dfca`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/a72dfca875b53af63ea5b2458252c6e0d7fb9498)).
- Add session branching, expanded conformance fixtures ([`21c735d`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/21c735d455f60d40fb9ad0c7730cfe01d480beb6)).
- Wire interactive TUI and add extension docs ([`7694d65`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/7694d659077b0721f575987b0661cc906499557c)).
- Add package manager, extensions, and fix Unicode panic ([`b2ff486`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/b2ff4862f27a4ee6aba5bb2ccbbcceaa1a0e2c16)).
- Port RPC mode, conformance, and benchmarks ([`cd23248`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/cd232486c0d1b0cf32cab77c4b3d87e74ed7a0c8)).
- Add login/logout slash commands to TUI ([`d8a093a`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d8a093a3e8dcbab8a0e2d85a68e8c87f38f5c88e)).
- Migrate extension runtime from QuickJS/JS to native Rust ([`d20f236`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/d20f2369fef9f3dfbb3c6a5bd93c60e1d08f1c99)).
- Migrate clipboard to arboard and add Copilot/GitLab OAuth providers ([`91d3f0b`](https://github.com/Dicklesworthstone/pi_agent_rust/commit/91d3f0b1a77bb10c5dbc42a1e2f6b5c3fa5e4be8)).

---

[Unreleased]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.2.0...HEAD
[v0.2.0]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.23...v0.2.0
[v0.1.23]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.22...v0.1.23
[v0.1.22]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.21...v0.1.22
[v0.1.20]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.19...v0.1.20
[v0.1.19]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.18...v0.1.19
[v0.1.18]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.17...v0.1.18
[v0.1.17]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.16...v0.1.17
[v0.1.16]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.15...v0.1.16
[v0.1.15]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.14...v0.1.15
[v0.1.14]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.13...v0.1.14
[v0.1.12]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.11...v0.1.12
[v0.1.11]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.10...v0.1.11
[v0.1.9]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.8...v0.1.9
[v0.1.8]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.7...v0.1.8
[v0.1.7]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.6...v0.1.7
[v0.1.6]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.5...v0.1.6
[v0.1.5]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.4...v0.1.5
[v0.1.4]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.3...v0.1.4
[v0.1.3]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.2...v0.1.3
[v0.1.2]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/v0.1.0...v0.1.2
[v0.1.0]: https://github.com/Dicklesworthstone/pi_agent_rust/compare/37b6c7b0...v0.1.0
