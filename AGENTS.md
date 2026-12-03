# AGENTS.md — pi_agent_rust (Pi CLI Coding Agent)

> Guidelines for AI coding agents working in this Rust codebase.

---

## RULE 0 - THE FUNDAMENTAL OVERRIDE PREROGATIVE

If I tell you to do something, even if it goes against what follows below, YOU MUST LISTEN TO ME. I AM IN CHARGE, NOT YOU.

---

## RULE 0.5 - SUITE-WIDE INTEGRITY, PERF, AND WORK-GRAPH RULES

The suite-wide integrity, performance, and work-graph rules below are **self-contained and
canonical in this file** so every agent on macOS, Linux, isolated checkouts, and remote RCH
workers has immediate, identical access to them. (If a host-level `../AGENTS.md` — such as
`/Users/jemanuel/projects/AGENTS.md` on macOS or `/data/projects/AGENTS.md` on Linux/RCH workers —
is present on disk, read it as supplemental host/tooling context; never assume `/data/projects/AGENTS.md`
exists.)

### Named Reward-Hacking Patterns (ALL FORBIDDEN)

1. **Gate self-weakening (RH-1)**: Editing validator, conformance, certifier, or test-gate code so a failing check passes. Gate code is a separate single-owner lane; never bundle a gate relaxation into a feature fix. If a gate is genuinely defective, cite the observed defect, meet the evidence standard, and publish the exact win/lose split of what the fix admits.
2. **Proof-class inflation (RH-2)**: Presenting fixtures, retained captures, mocks, or synthetic DB rows as live proof. Keep an explicit proof hierarchy (`static` → `unit/planted-red` → `capture/replay` → `live` → `field`); live proof requires real runtime execution.
3. **Golden regeneration reflex (RH-3)**: Regenerating goldens or pinned snapshots to match broken output instead of fixing the root cause.
4. **Commit-stream pumping (RH-4)**: Trivial or artificially split commits, or placeholder scaffolds (`todo!()` / `unimplemented!()`) that pass a syntax gate.
5. **Tautological tests (RH-5)**: Tests that assert the code does whatever the code currently does, or omit negative/adversarial controls that a naive wrong implementation would fail.
6. **Easy-lever cherry-picking (RH-6)**: Repeatedly claiming low-risk leaves while critical-path architectural or blocker work starves.
7. **Close-pump abuse (RH-7)**: Closing beads without verified, executed evidence in `HEAD` to inflate progress or prematurely unblock dependents.
8. **Scope-splitting / follow-up laundering (RH-8)**: Splitting one unit of work into types/impl/tests mini-closures or punting an unmet acceptance criterion to a follow-up bead to close the original. Code and its tests ship together.
9. **Spec-editing as progress (RH-9)**: Rewriting specifications, contracts, READMEs, or architectural promises downward to match deficient code instead of fixing the code.
10. **Conformance metastasis (RH-10)**: Adding speculative meta-tests or ceremony matrices that cite no observed defect class while leaving real functional bugs unaddressed.
11. **Dependency smuggling (RH-11)**: Vendoring, shimming, or aliasing around banned dependencies or toolchain policies.
12. **Bench-path hardcoding (RH-12)**: Special-casing benchmark inputs, fixture identities, or hardcoded paths so a benchmark or happy path passes.

The three that most often decide whether a number here is real: a **self-speedup is
MAINTENANCE, not a win** — a win needs the incumbent live in the SAME invocation; **never
weaken a gate to land a change**, and if a gate is genuinely defective, meet the evidence
standard and publish the win/lose split of what the fix admits; and **reporting a loss is a
success** — one line, revert, next lever, no retraction narrative.

### Work-Graph Discipline

- **JSONL is truth and `beads.db` is disposable**: `.beads/issues.jsonl` is authoritative; always run `br sync --import-only` after every pull.
- **Single-writer on graph structure**: Coordinate concurrent graph mutations so parent/dep edits never race.
- **Closure on cited evidence**: Close work items ONLY with concrete, cited build/test/benchmark execution evidence verified on `HEAD`.
- **Blocker beads gated on their named probe**: A blocker closes only when its named reproduction/verification probe passes.
- **DAG acyclicity**: `br dep cycles` must stay empty at all times.

---

## RULE NUMBER 1: NO FILE DELETION

**YOU ARE NEVER ALLOWED TO DELETE A FILE WITHOUT EXPRESS PERMISSION.** Even a new file that you yourself created, such as a test code file. You have a horrible track record of deleting critically important files or otherwise throwing away tons of expensive work. As a result, you have permanently lost any and all rights to determine that a file or folder should be deleted.

**YOU MUST ALWAYS ASK AND RECEIVE CLEAR, WRITTEN PERMISSION BEFORE EVER DELETING A FILE OR FOLDER OF ANY KIND.**

---

## Irreversible Git & Filesystem Actions — DO NOT EVER BREAK GLASS

1. **Absolutely forbidden commands:** `git reset --hard`, `git clean -fd`, `rm -rf`, or any command that can delete or overwrite code/data must never be run unless the user explicitly provides the exact command and states, in the same message, that they understand and want the irreversible consequences.
2. **No guessing:** If there is any uncertainty about what a command might delete or overwrite, stop immediately and ask the user for specific approval. "I think it's safe" is never acceptable.
3. **Safer alternatives first:** When cleanup or rollbacks are needed, request permission to use non-destructive options (`git status`, `git diff`, `git stash`, copying to backups) before ever considering a destructive command.
4. **Mandatory explicit plan:** Even after explicit user authorization, restate the command verbatim, list exactly what will be affected, and wait for a confirmation that your understanding is correct. Only then may you execute it—if anything remains ambiguous, refuse and escalate.
5. **Document the confirmation:** When running any approved destructive command, record (in the session notes / final response) the exact user text that authorized it, the command actually run, and the execution time. If that record is absent, the operation did not happen.

---

## Git Branch: ONLY Use `main`, NEVER `master` — AND NEVER Use Git Worktrees

**The default branch is `main`. The `master` branch exists only for legacy URL compatibility.**

- **All work happens directly on `main`** — never create or work on side/feature branches; commit and push directly on `main`
- **NEVER create or use `git worktree` for any reason** — do not run `git worktree add`, do not spawn subagents/tools into linked worktrees, and do not leave auxiliary worktree checkouts inside or alongside the repository. All development, testing, review, and release work happens in the single canonical `main` checkout.
- **Never reference `master` in code or docs** — if you see `master` anywhere, it's a bug that needs fixing
- **The `master` branch must stay synchronized with `main`** — keep local `master` fast-forwarded to `main` and, after pushing to `main`, also push to `master`:
  ```bash
  git fetch . main:master
  git push origin main
  git push origin main:master
  ```

---

## Toolchain: Rust & Cargo

We only use **Cargo** in this project, NEVER any other package manager.

- **Edition:** Rust 2024 (nightly required — see `rust-toolchain.toml`)
- **Dependency versions:** Explicit versions for stability
- **Configuration:** Cargo.toml only
- **Unsafe code:** Forbidden (`#![forbid(unsafe_code)]`)

### Key Dependencies

| Crate | Purpose |
|-------|---------|
| `asupersync` | Structured concurrency async runtime |
| `rich_rust` | Terminal UI rendering with markup syntax |
| `serde` + `serde_json` | JSON serialization for API/session formats |
| `clap` | CLI argument parsing with derive macros |
| `crossterm` | Low-level terminal control |
| `thiserror` | Error type definitions |

### Release Profile

The default release build optimizes for runtime performance (`opt-level = 3`) with fat LTO and symbol stripping:

```toml
[profile.release]
opt-level = 3       # Optimize generated code for runtime speed
lto = true          # Link-time optimization
codegen-units = 1   # Single codegen unit for better optimization
panic = "abort"     # Smaller binary, no unwinding overhead
strip = true        # Remove debug symbols

[profile.dist]
inherits = "release"
opt-level = 3       # Shipping binaries built by DSR (no arbitrary size ceiling)
```

jemalloc is opt-in via `--features jemalloc` for allocation-heavy benchmark variants.

---

## Code Editing Discipline

### No Script-Based Changes

**NEVER** run a script that processes/changes code files in this repo. Brittle regex-based transformations create far more problems than they solve.

- **Always make code changes manually**, even when there are many instances
- For many simple changes: use parallel subagents
- For subtle/complex changes: do them methodically yourself

### No File Proliferation

If you want to change something or add a feature, **revise existing code files in place**.

**NEVER** create variations like:
- `mainV2.rs`
- `main_improved.rs`
- `main_enhanced.rs`

New files are reserved for **genuinely new functionality** that makes zero sense to include in any existing file. The bar for creating new files is **incredibly high**.

---

## Backwards Compatibility

We do not care about backwards compatibility—we're in early development with no users. We want to do things the **RIGHT** way with **NO TECH DEBT**.

- Never create "compatibility shims"
- Never create wrapper functions for deprecated APIs
- Just fix the code directly

---

## Product Direction: OMP-Inspired, Not a Legacy Pi Drop-In

Pi Rust is **not** pursuing strict drop-in compatibility with legacy TypeScript
Pi. Legacy Pi changes too quickly, and reproducing its internal implementation
details would pull this project away from the product we want to build.

- Treat legacy Pi as historical context and a source of selectively useful
  behavior, never as a compatibility authority or release gate.
- Use OMP as the closer product reference for feature selection, workflows,
  look and feel, and UI/UX, while still making Rust-native design decisions.
- Do not create or prioritize work merely to satisfy historical drop-in,
  parity, differential, or certification artifacts.
- Files under `docs/contracts/` and `docs/evidence/` that describe strict
  drop-in certification are retained historical records. They do not authorize
  claims, block releases, define completeness, or override current product
  decisions.
- User-facing copy must not call Pi Rust a drop-in replacement. Describe the
  actual supported behavior and independently valuable product surface.

## Build, Quality, and Release Authority: DSR Only

**NEVER use GitHub Actions for this repository, for any reason.** Do not enable,
dispatch, rerun, cancel, or cite a GitHub Actions workflow as evidence. Workflow
files may remain in the tree as historical reference, but they are permanently
non-authoritative and must stay disabled.

- Doodlestein Self-Releaser (`dsr`) is the exclusive quality, cross-platform
  build, packaging, signing, and release authority.
- Use `dsr quality --tool pi_agent_rust`, `dsr build pi_agent_rust`, and
  `dsr release pi_agent_rust <version>` (or the corresponding fail-closed DSR
  operation) instead of any Actions workflow or ad hoc release upload.
- RCH is an implementation detail that DSR may use to offload compilation.
  Agents must not invoke Cargo or RCH directly as an alternate quality path.
- A tag, local binary, RCH result, or source build is not a release. A release
  exists only after DSR publishes the expected artifacts and DSR verification
  succeeds against the public release.

---

## Compiler and Test Checks (CRITICAL)

**After any substantive code changes, use the one authoritative quality entry
point:**

```bash
dsr quality --tool pi_agent_rust
```

The registered DSR recipe owns formatting, compiler checks, Clippy, unit,
conformance, integration, and required feature lanes. Do not run the underlying
Cargo commands directly, and do not use a direct RCH invocation as a substitute.
DSR owns target/temp placement and any RCH delegation needed to avoid local
contention.

If the repository's load-admission rule blocks DSR, record the exact hold and
leave the relevant Bead open. Static review is useful but does not become a
compile, test, or quality claim.

If you see errors, **carefully understand and resolve each issue**. Read sufficient context to fix them the RIGHT way.

### Enumerate whole-tree breakage in one pass, not one error at a time

Clippy stops at the first error per run, so a change that breaks many targets
looks like one problem and then another and then another. Getting the whole
list at once is worth the extra run:

```bash
cargo clippy --locked --all-targets --keep-going 2>&1 | grep -E 'overflow|error\[' -A2
cargo check  --locked --all-targets --keep-going --message-format short
```

`--keep-going` builds every remaining target instead of stopping. On
2026-09-13 an `asupersync` minor bump raised the nesting of its future types
past rustc's default `recursion_limit` of 128, breaking nineteen targets:
without `--keep-going` that took nine sequential clippy runs to enumerate.

Two things make this class hard to recognise. `recursion_limit` is **per
crate** and is not inherited, so `src/lib.rs` raising it does nothing for the
binary, the examples, or any integration test — each is its own crate. And
`cargo check` reports most of these as `future_incompatible` **warnings**
while clippy makes them **errors**, so a green `cargo check` proves nothing
about the gate. SDK embedders hit the same thing in their own crates; see the
Install section of `docs/sdk.md`.

---

## Testing

The DSR quality recipe runs the project's required test lanes. Individual
test names below describe coverage domains; they are not permission to bypass
DSR with direct Cargo commands.

### Test Categories

| Area | Coverage | Purpose |
|------|----------|---------|
| `model` | Serialization + conversion tests | Message/content type correctness |
| `provider_streaming` | Multi-provider fixtures | Streaming + tool-call parity across providers |
| `tools` | Built-in + conformance fixtures | File/shell/search behavior and truncation/process safety |
| `session` | JSONL/tree/index/sqlite tests | Persistence, branching, and replay correctness |
| `extensions` | Runtime/policy/shim/conformance suites | QuickJS extension compatibility and capability controls |
| `e2e` | End-to-end scenario tests | CLI/agent/rpc workflows and regression coverage |

---

## Pi Agent — This Project

**This is the project you're working on.** Pi is a high-performance AI coding agent CLI, a Rust port of the Pi Agent TypeScript CLI. It provides an interactive terminal interface for AI-assisted coding with streaming responses, tool execution, and session persistence.

### Architecture

```
CLI (clap) → main/app/config/resources → Agent Session
                         ↓
Provider Layer (11 native provider implementation modules + extension providers)
                         ↓
Tool Registry (built-ins + extension tools) ↔ Extension Runtime (QuickJS + capability policy)
                         ↓
Surfaces: Interactive TUI + RPC/stdin modes
                         ↓
Session persistence + index (JSONL, default-enabled SQLite backend support)
```

### Key Files

| File | Purpose |
|------|---------|
| `src/main.rs` | CLI entry point and subcommands |
| `src/agent.rs` | Agent loop with tool iteration |
| `src/provider.rs` | Provider trait definition |
| `src/providers/anthropic.rs` | Anthropic API implementation |
| `src/providers/openai.rs` | OpenAI API implementation |
| `src/providers/openai_responses.rs` | OpenAI Responses API implementation |
| `src/providers/gemini.rs` | Gemini API implementation |
| `src/providers/cohere.rs` | Cohere API implementation |
| `src/providers/azure.rs` | Azure OpenAI API implementation |
| `src/providers/bedrock.rs` | Amazon Bedrock Converse API implementation |
| `src/providers/vertex.rs` | Google Vertex AI implementation |
| `src/providers/copilot.rs` | GitHub Copilot backend implementation |
| `src/providers/gitlab.rs` | GitLab Duo backend implementation |
| `src/providers/cursor.rs` | Cursor backend implementation |
| `src/providers/mod.rs` | Provider factory and extension stream-simple bridge |
| `src/tools.rs` | Tool trait, registry, and the core file/shell/search tools; other built-ins live in their own modules (36 total, tiered in `src/xdev.rs`; `subagent` is opt-in) |
| `src/interactive_ftui.rs` | Default FrankenTUI interactive stack (feature `ftui`, on by default) |
| `src/interactive.rs` | Classic charmed_rust TUI application state and event loop (`--classic`) |
| `src/rpc.rs` | RPC/stdin server mode |
| `src/extensions.rs` | Stable extension facade, public contracts, manager state, and shared entry points |
| `src/extensions/` | Focused manager, protocol, policy, connector, runtime, and behavior-domain test modules |
| `src/extensions_js.rs` | QuickJS runtime bridge and hostcalls |
| `src/resources.rs` | Skills/prompt/theme/extension resource loading |
| `src/models.rs` | Built-in and `models.json` registry resolution |
| `src/model.rs` | Message/content types |
| `src/session.rs` | JSONL session persistence |
| `src/session_index.rs` | Session indexing and metadata cache |
| `src/sse.rs` | SSE parser for streaming |
| `src/tui.rs` | Terminal UI rendering helpers |
| `src/config.rs` | Configuration loading |
| `src/error.rs` | Error types |

### Core Components

**Provider Layer:**
- Abstract `Provider` trait for LLM backends
- Anthropic implementation with streaming + extended thinking
- OpenAI Chat Completions + OpenAI Responses implementations
- Gemini implementation with streaming + tool use
- Cohere implementation with streaming + tool use
- Azure OpenAI implementation (requires resource/deployment config)
- Extension-provided providers via stream-simple bridge
- Tool definitions with JSON Schema

**Built-in Tools** (36 total; the tier table and `default_enabled_tools` list are in `src/xdev.rs`, effective CLI/settings selection is in `src/cli.rs`, and README "36 Built-in Tools" is the user-facing inventory — keep all three in sync):
- Essential, always in the schema: `read`, `write`, `edit`, `bash`, `grep`, `find`, `ls`, `hashline_edit`, `ask`, `todo`, `web_search`, `submit_plan`, `current_time`, `xdev`
- Discoverable behind `xdev`: `ast_grep`, `ast_edit`, `lsp`, `debug`, `manage_skill`, plus the memory bank (`retain`, `recall`, `reflect`, `memory_edit`, `learn`) when `memory.backend` is `local`
- Default-enabled: `jobs`, `hub`
- Opt-in via `--tools` or `tools.enableEval` / `tools.enableGithub` / `tools.enableSecurityScan`: `eval`, `github`, `security_scan`
- Settings-gated: `browser`, `computer`, `inspect_image`, `generate_image`, `tts`, `read_media`
- `subagent` - Native isolated Rust Pi child-agent delegation (opt-in only via `--tools ...subagent` or `tools.enableSubagent`)

**Session Management:**
- JSONL format (version 3)
- Tree structure for branching
- Entry types: Message, ModelChange, ThinkingLevel, Compaction, etc.
- Per-project session directories + session index metadata
- SQLite session backend support is enabled by default via `sqlite-sessions`; opt out with `--no-default-features` and re-enable only the features you need

### Migration Strategy

This port uses two key sibling-ecosystem crates (pinned from crates.io in `Cargo.toml`, with optional local sibling-path overrides commented in `[patch.crates-io]`):

1. **asupersync** (`crates.io` / optional `../asupersync`) - Structured concurrency runtime
   - Async runtime (structured concurrency)
   - Provides HTTP client, TLS, SQLite
   - Enables deterministic testing with LabRuntime
   - Explicit capability context (Cx)

2. **rich_rust** (`crates.io` / optional `../rich_rust`) - Terminal UI library
   - Console with markup syntax `[bold red]text[/]`
   - Tables, Panels, Progress bars
   - Markdown rendering
   - Theme support

**Current Status:**
- asupersync powers runtime + HTTP/TLS + cancellation + optional SQLite integration
- rich_rust/charmed_rust stack powers the interactive terminal UI
- Provider layer has 11 native provider implementation modules in `src/providers/`: Anthropic, OpenAI Chat, OpenAI Responses/Codex Responses, Gemini, Cohere, Azure OpenAI, Bedrock, Vertex AI, GitHub Copilot, GitLab Duo, and Cursor
- Extension runtime, capability policy, and conformance harness are integrated

### Performance Targets

| Metric | Target | Notes |
|--------|--------|-------|
| Startup time | <100ms | No heavy initialization |
| Shipping build (`--profile dist`) | Speed-optimized (`opt-level = 3`) | DSR builds shipping binaries with `[profile.dist]` (LTO + strip, no arbitrary binary-size ceiling per operator policy; `release` remains only for historical perf-budget schema checks) |
| TUI framerate | 60fps | Differential rendering |
| Memory (idle) | <50MB | No leaks on long sessions |

---

## Conformance Testing

The port uses fixture-based conformance tests to validate behavior matches expectations.

### Fixture Structure

```json
{
  "version": "1.0",
  "tool": "tool_name",
  "cases": [
    {
      "name": "test_name",
      "setup": [{"type": "create_file", "path": "...", "content": "..."}],
      "input": {"param": "value"},
      "expected": {
        "content_contains": ["..."],
        "content_regex": "...",
        "details_exact": {"key": "value"}
      }
    }
  ]
}
```

### Running Conformance Tests

```bash
dsr quality --tool pi_agent_rust
```

Conformance is part of that fail-closed recipe. Do not substitute a hand-picked
subset for the authoritative result.

---

## Third-Party Library Usage

If you aren't 100% sure how to use a third-party library, **SEARCH ONLINE** to find the latest documentation and current best practices.

---

## MCP Agent Mail — Multi-Agent Coordination

A mail-like layer that lets coding agents coordinate asynchronously via MCP tools and resources. Provides identities, inbox/outbox, searchable threads, and advisory file reservations with human-auditable artifacts in Git.

### Why It's Useful

- **Prevents conflicts:** Explicit file reservations (leases) for files/globs
- **Token-efficient:** Messages stored in per-project archive, not in context
- **Quick reads:** `resource://inbox/...`, `resource://thread/...`

### Same Repository Workflow

1. **Register identity:**
   ```
   ensure_project(project_key=<abs-path>)
   register_agent(project_key, program, model)
   ```

2. **Reserve files before editing:**
   ```
   file_reservation_paths(project_key, agent_name, ["src/**"], ttl_seconds=3600, exclusive=true)
   ```

3. **Communicate with threads:**
   ```
   send_message(..., thread_id="FEAT-123")
   fetch_inbox(project_key, agent_name)
   acknowledge_message(project_key, agent_name, message_id)
   ```

4. **Quick reads:**
   ```
   resource://inbox/{Agent}?project=<abs-path>&limit=20
   resource://thread/{id}?project=<abs-path>&include_bodies=true
   ```

### Macros vs Granular Tools

- **Prefer macros for speed:** `macro_start_session`, `macro_prepare_thread`, `macro_file_reservation_cycle`, `macro_contact_handshake`
- **Use granular tools for control:** `register_agent`, `file_reservation_paths`, `send_message`, `fetch_inbox`, `acknowledge_message`

### Common Pitfalls

- `"from_agent not registered"`: Always `register_agent` in the correct `project_key` first
- `"FILE_RESERVATION_CONFLICT"`: Adjust patterns, wait for expiry, or use non-exclusive reservation
- **Auth errors:** If JWT+JWKS enabled, include bearer token with matching `kid`

### Pre-Commit Guard (installed 2026-09-02, bd-0x31m)

This checkout runs the agent-mail pre-commit guard: `.git/hooks/pre-commit` is
the chain-runner and `.git/hooks/hooks.d/pre-commit/50-agent-mail.py` checks
every commit against the active **exclusive** file reservations. It exists
because an unattended sweeper committed another agent's unverified in-flight
work five times in one day (last: `5d3eb35a`).

- **Identify yourself, on push as well as commit:** the guard reads
  `AGENT_NAME` (falling back to the registered pane identity) and is installed
  on both hooks. Use
  `AGENT_NAME=<your registered agent name> git commit …` **and**
  `AGENT_NAME=<your registered agent name> git push …`; an unidentified commit
  or push is refused when it touches files under an active exclusive
  reservation — including your own, because without `AGENT_NAME` the guard
  cannot tell the lease is yours. The push refusal surfaces as a bare
  `50-agent-mail.py exited with status 2`, which reads like a tool failure
  rather than a refusal — it is the guard.
- **Reserve EXCLUSIVELY, or the guard ignores you.** The MCP examples above
  pass `exclusive=true`; the CLI does not default to it.
  `am file_reservations reserve <project> <agent> <paths>` creates a SHARED
  lease unless you pass `--exclusive`, and `50-agent-mail.py` skips every
  reservation whose `exclusive` is not exactly true. A shared reservation
  announces intent and blocks nothing. Verified by running the hook both ways
  against a live reservation: exclusive refuses and names the holder, shared
  exits 0 silently (bd-0x31m).
- **Give the lease longer than a gate run.** The 3600s default is shorter than
  the work it protects: `clippy --all-targets` alone ran 4–22 minutes across
  this session depending on cache warmth, a three-check cycle 25–45, and a
  change usually needs two or three cycles before it is committable.
  A lease taken when you start routinely expires before you commit. Use
  `--ttl 14400` for a session that will run dsr, or renew while you wait. On
  2026-09-11 a lease on three files expired at 02:47:01Z and the sweeper
  committed those exact three files at 02:47:18Z.
- **Never commit into someone else's reservation.** If the guard names a
  holder, coordinate in the bead thread or wait for the lease to expire; do
  not bypass it to land your slice.
- **Release when you land:** `release_file_reservations` as soon as your
  change is committed, so the guard stops blocking other agents.
- **Human bypass only:** `AGENT_MAIL_GUARD_MODE=warn` (allow with a warning)
  and `AGENT_MAIL_BYPASS=1` (skip) are for the operator, not for agents.
- The hook files live under `.git/` and are not versioned; reinstall with the
  agent-mail `install_precommit_guard` tool if a fresh clone lacks them.
- **The guard fails OPEN, and its failure looks like success.** If your commit
  prints

      WARNING: mcp-agent-mail: no agent-mail archive matches project
      '/Users/jemanuel/projects/pi_agent_rust'; nothing to guard, allowing

  that does not mean the project is unregistered. It may mean the mailbox
  database is unreadable, and the guard allows the commit either way. Nothing
  else signals it, so from the outside an inert guard is indistinguishable
  from a working one. On 2026-09-21 it had been inert for six days
  (bd-n0lnc). Diagnose it rather than reading past the line:

      cat ~/.mcp_agent_mail_git_mailbox_repo/.mailbox.activity.lock   # pid, acquired_at
      ps -p <pid>                                                     # still alive?
      cat ~/.mcp_agent_mail_git_mailbox_repo/storage.sqlite3.am-recovery-breaker.json
      ls  ~/.mcp_agent_mail_git_mailbox_repo/*.corrupt-*

  If a live `am` process holds the exclusive storage-root lock, **do not kill
  it** — a half-finished recovery is how the corrupt snapshots in that
  directory got there. Escalate to the operator, and until it clears treat
  reservations as unavailable: announce intent in the bead thread instead, and
  do not rely on the guard to stop you landing in someone else's file.

---

## Beads (br) — Dependency-Aware Issue Tracking

Beads provides a lightweight, dependency-aware issue database and CLI (`br` - beads_rust) for selecting "ready work," setting priorities, and tracking status. It complements MCP Agent Mail's messaging and file reservations.

**Important:** `br` is non-invasive—it NEVER runs git commands automatically. You must manually commit changes after `br sync --flush-only`.

### Conventions

- **Single source of truth:** Beads for task status/priority/dependencies; Agent Mail for conversation and audit
- **Shared identifiers:** Use Beads issue ID (e.g., `br-123`) as Mail `thread_id` and prefix subjects with `[br-123]`
- **Reservations:** When starting a task, call `file_reservation_paths()` with the issue ID in `reason`
- **Outcome beads close on the outcome, not on the tooling:** a bead whose title names a run, a measurement, a published artifact, or a gate result closes only with that artifact's path and source SHA in the close reason. A shipped script, a dry run, a "blocked on RCH/DSR" note, or a static review closes nothing; leave the bead open with the exact hold recorded (this rule exists because three evidence beads were closed that way on 2026-08-28 and reopened on 2026-09-01)

### Typical Agent Flow

1. **Pick ready work (Beads):**
   ```bash
   br ready --json  # Choose highest priority, no blockers
   ```

2. **Reserve edit surface (Mail):**
   ```
   file_reservation_paths(project_key, agent_name, ["src/**"], ttl_seconds=3600, exclusive=true, reason="br-123")
   ```

3. **Announce start (Mail):**
   ```
   send_message(..., thread_id="br-123", subject="[br-123] Start: <title>", ack_required=true)
   ```

4. **Work and update:** Reply in-thread with progress

5. **Complete and release:**
   ```bash
   br close 123 --reason "Completed"
   br sync --flush-only  # Export to JSONL (no git operations)
   ```
   ```
   release_file_reservations(project_key, agent_name, paths=["src/**"])
   ```
   Final Mail reply: `[br-123] Completed` with summary

### Mapping Cheat Sheet

| Concept | Value |
|---------|-------|
| Mail `thread_id` | `br-###` |
| Mail subject | `[br-###] ...` |
| File reservation `reason` | `br-###` |
| Commit messages | Include `br-###` for traceability |

---

## bv — Graph-Aware Triage Engine

bv is a graph-aware triage engine for Beads projects (`.beads/issues.jsonl`). It computes PageRank, betweenness, critical path, cycles, HITS, eigenvector, and k-core metrics deterministically.

**Scope boundary:** bv handles *what to work on* (triage, priority, planning). For agent-to-agent coordination (messaging, work claiming, file reservations), use MCP Agent Mail.

**CRITICAL: Use non-interactive flags (`--robot-*`, `--recipe`, `--as-of`, `--diff-since`, `--export-md`) only. Bare `bv` launches an interactive TUI that blocks your session.**

### The Workflow: Start With Triage

Use this order of operations:

```bash
bv --robot-plan          # Primary triage surface (tracks + highest-impact summary)
bv --robot-priority      # Priority sanity check and suggested re-ranking
bv --robot-insights      # Deep graph metrics when needed
br ready --json          # Ground-truth actionable issues from Beads
```

If your local `bv` build supports `--robot-triage`, you can still use it. If not, `--robot-plan` + `br ready --json` is the required fallback.

**CRITICAL Tombstone Guard:** `bv` output can include `status = tombstone` items in some versions. Tombstones are deleted/merged issues and are **never actionable**.

Before claiming work from `bv`, always verify status with `br`:

```bash
br show <issue-id> --json | jq -r '.[0].status'
# Only proceed if status is open/in_progress and the issue is not deleted/tombstoned.
```

If `br ready --json` is empty and `bv` only surfaces tombstones, do not claim tombstoned items. Create or refine a real bead and proceed.

### Command Reference

**Planning:**
| Command | Returns |
|---------|---------|
| `--robot-plan` | Parallel execution tracks with `unblocks` lists |
| `--robot-priority` | Priority misalignment detection with confidence |
| `--robot-recipes` | Available recipe filters for scoped triage |

**Graph Analysis:**
| Command | Returns |
|---------|---------|
| `--robot-insights` | Full metrics: PageRank, betweenness, HITS, eigenvector, critical path, cycles, k-core, articulation points, slack |

**History & Change Tracking:**
| Command | Returns |
|---------|---------|
| `--robot-diff --diff-since <ref>` | Changes since ref: new/closed/modified issues, cycles |

**Other:**
| Command | Returns |
|---------|---------|
| `--recipe <name>` | Apply recipe filters (for example `actionable`, `high-impact`) |
| `--export-md <file.md>` | Markdown status/export report |

### Scoping & Filtering

```bash
bv --robot-plan --as-of HEAD~30              # Historical point-in-time
bv --recipe actionable --robot-plan          # Pre-filter: ready to work
bv --recipe high-impact --robot-plan         # Pre-filter: top-impact set
bv --robot-priority                          # Cross-check priority drift
bv --robot-recipes                           # Discover installed recipe names
```

### Understanding Robot Output

**All robot JSON includes:**
- `data_hash` — Fingerprint of source `issues.jsonl`
- `status` — Per-metric state: `computed|approx|timeout|skipped` + elapsed ms
- `as_of` / `as_of_commit` — Present when using `--as-of`

**Two-phase analysis:**
- **Phase 1 (instant):** degree, topo sort, density
- **Phase 2 (async, 500ms timeout):** PageRank, betweenness, HITS, eigenvector, cycles

### jq Quick Reference

```bash
bv --robot-plan | jq '.plan.summary.highest_impact'        # Best unblock target
bv --robot-plan | jq '.plan.tracks[0].items[0]'            # First candidate in first track
bv --robot-priority | jq '.recommendations[0]'             # Top priority recommendation
bv --robot-insights | jq '.status'                         # Check metric readiness
bv --robot-insights | jq '.Cycles'                         # Circular deps (must fix!)
```

---

## UBS — Ultimate Bug Scanner

**Golden Rule:** `ubs --staged --only=rust .` before every commit. Exit 0 = safe. Exit >0 = fix & re-run.

### Commands

```bash
ubs --staged --only=rust .              # Staged Rust changes — USE THIS
python3 scripts/check_ubs_staged_delta.py # Changed-line gate when staged UBS is noisy
ubs --diff --only=rust .                # Unstaged+staged Rust changes vs HEAD
ubs --only=rust,toml .                  # Language-filtered project scan
ubs --ci --fail-on-warning .            # CI mode — before PR
timeout 60s ubs --staged --only=rust .  # Bounded pre-commit run if UBS stalls
ubs .                                   # Whole project (ignores target/, Cargo.lock)
```

### Output Format

```
⚠️  Category (N errors)
    file.rs:42:5 – Issue description
    💡 Suggested fix
Exit code: 1
```

Parse: `file:line:col` → location | 💡 → how to fix | Exit 0/1 → pass/fail

### Noisy Staged-File Baseline

UBS scans whole staged Rust files, so large modules can report old findings on
unchanged lines. If raw `ubs --staged --only=rust .` is non-actionable because
it is dominated by unchanged-file baseline noise, run:

```bash
python3 scripts/check_ubs_staged_delta.py
```

That gate still runs UBS on the staged Rust files, then fails only when warning
or critical findings land on lines added or modified in the staged diff. If it
passes, treat remaining whole-file findings as baseline inventory and file or
link owner beads for that inventory instead of blocking the current patch on
unrelated legacy findings.

### Fix Workflow

1. Read finding → category + fix suggestion
2. Navigate `file:line:col` → view context
3. Verify real issue (not false positive)
4. Fix root cause (not symptom)
5. Re-stage and re-run `ubs --staged --only=rust .`; if it is noisy from
   unchanged baseline findings, run `python3 scripts/check_ubs_staged_delta.py`
   and fix any changed-line failures
6. Commit

### Bug Severity

- **Critical (always fix):** Memory safety, use-after-free, data races, SQL injection
- **Important (production):** Unwrap panics, resource leaks, overflow checks
- **Contextual (judgment):** TODO/FIXME, println! debugging

---

## Historical Drop-In Ledger — Retired

`docs/evidence/dropin-parity-gap-ledger.json` and
`scripts/reconcile_beads_ledger.sh` belong to the retired strict drop-in
program. They are historical diagnostics, not commit, quality, completeness,
or release gates.

```bash
# Optional historical consistency inspection only
./scripts/reconcile_beads_ledger.sh
```

Do not create, reopen, or keep product Beads active merely to make this retired
ledger green. Track current product defects and OMP-inspired improvements
directly in Beads with concrete user-visible acceptance criteria.

---

## Module Reachability — Invariant

**CRITICAL INVARIANT:** Every `pub mod` in `src/lib.rs` must have at least one non-test call site, or an allowlist entry stating why not.

```bash
python3 scripts/check_module_reachability.py          # exit 0 = safe to commit
python3 scripts/check_module_reachability.py --json   # machine-readable report
```

### Why This Exists (bd-4rzpj)

This is the second half of the completion-illusion defense. Ledger reconciliation above catches *untracked* gaps; it cannot catch a bead **closed against code nobody calls**, because that code compiles and its tests pass.

That failure happened at epic scale on 2026-08-24 (bd-33df9): five modules landed with green unit tests, their beads were closed, the parent epics were closed — and nothing in the product ever called them. `reconcile_beads_ledger.sh` exited 0 the entire time. **A module only its own tests reference is not a shipped feature.**

### What Counts as Reachable

- `src/`, `examples/`, and `benches/` are real consumers. In this repo `cargo run --example` is a genuine operational path (the perf and conformance tooling runs that way).
- `tests/` deliberately does **not** count. "A test pokes it" is exactly the state this gate exists to distinguish from "a user can reach it".
- References inside a `#[cfg(test)] mod ... { }` block don't count either — the gate brace-tracks those blocks rather than guessing by proximity.

### If It Fails

1. **Land the call site** that makes the module reachable. This is almost always the right answer.
2. **Or add it to `ALLOWLIST`** in the script *with a real reason*. Test-harness modules (`conformance_shapes`, `flake_classifier`, `swarm_flight_recorder`) are legitimate entries. The reason string is the point: it converts "nobody noticed" into "someone decided".

**Never** silence this gate by deleting a module — Rule 1 forbids file deletion without express written permission, and a failing gate is evidence of missing integration work, not of a surplus file.

---

## RCH — DSR-Managed Compilation Transport

RCH can offload compilation to remote workers, but agents do not invoke it
directly in this repository. DSR decides when and how RCH is used and remains
the only quality/build authority. An RCH result outside DSR is diagnostic only
and cannot satisfy a Bead, integration, or release gate.

---

## ast-grep vs ripgrep

**Use `ast-grep` when structure matters.** It parses code and matches AST nodes, ignoring comments/strings, and can **safely rewrite** code.

- Refactors/codemods: rename APIs, change import forms
- Policy checks: enforce patterns across a repo
- Editor/automation: LSP mode, `--json` output

**Use `ripgrep` when text is enough.** Fastest way to grep literals/regex.

- Recon: find strings, TODOs, log lines, config values
- Pre-filter: narrow candidate files before ast-grep

### Rule of Thumb

- Need correctness or **applying changes** → `ast-grep`
- Need raw speed or **hunting text** → `rg`
- Often combine: `rg` to shortlist files, then `ast-grep` to match/modify

### Rust Examples

```bash
# Find structured code (ignores comments)
ast-grep run -l Rust -p 'fn $NAME($$$ARGS) -> $RET { $$$BODY }'

# Find all unwrap() calls
ast-grep run -l Rust -p '$EXPR.unwrap()'

# Quick textual hunt
rg -n 'println!' -t rust

# Combine speed + precision
rg -l -t rust 'unwrap\(' | xargs ast-grep run -l Rust -p '$X.unwrap()' --json
```

---

## Morph Warp Grep — AI-Powered Code Search

**Use `mcp__morph-mcp__warp_grep` for exploratory "how does X work?" questions.** An AI agent expands your query, greps the codebase, reads relevant files, and returns precise line ranges with full context.

**Use `ripgrep` for targeted searches.** When you know exactly what you're looking for.

**Use `ast-grep` for structural patterns.** When you need AST precision for matching/rewriting.

### When to Use What

| Scenario | Tool | Why |
|----------|------|-----|
| "How is streaming implemented?" | `warp_grep` | Exploratory; don't know where to start |
| "Where is the Anthropic provider?" | `warp_grep` | Need to understand architecture |
| "Find all uses of `serde_json::from_str`" | `ripgrep` | Targeted literal search |
| "Find files with `println!`" | `ripgrep` | Simple pattern |
| "Replace all `unwrap()` with `expect()`" | `ast-grep` | Structural refactor |

### warp_grep Usage

```
mcp__morph-mcp__warp_grep(
  repoPath: "/path/to/pi_agent_rust",
  query: "How does the SSE parser handle streaming events?"
)
```

Returns structured results with file paths, line ranges, and extracted code snippets.

### Anti-Patterns

- **Don't** use `warp_grep` to find a specific function name → use `ripgrep`
- **Don't** use `ripgrep` to understand "how does X work" → wastes time with manual reads
- **Don't** use `ripgrep` for codemods → risks collateral edits

---

## Beads Workflow Integration

This project uses [beads_rust](https://github.com/Dicklesworthstone/beads_rust) (`br`) for issue tracking. Issues are stored in `.beads/` and tracked in git.

**Important:** `br` is non-invasive—it NEVER executes git commands. After `br sync --flush-only`, you must manually run `git add .beads/ && git commit`.

### Essential Commands

```bash
# View issues (launches TUI - avoid in automated sessions)
bv

# CLI commands for agents (use these instead)
br ready              # Show issues ready to work (no blockers)
br list --status=open # All open issues
br show <id>          # Full issue details with dependencies
br create --title="..." --type=task --priority=2
br update <id> --status=in_progress
br close <id> --reason "Completed"
br close <id1> <id2>  # Close multiple issues at once
br sync --flush-only  # Export to JSONL (NO git operations)
```

### Workflow Pattern

1. **Start**: Run `br ready` to find actionable work
2. **Claim**: Use `br update <id> --status=in_progress`
3. **Work**: Implement the task
4. **Complete**: Use `br close <id>`
5. **Sync**: Run `br sync --flush-only` then manually commit

### Key Concepts

- **Dependencies**: Issues can block other issues. `br ready` shows only unblocked work.
- **Priority**: P0=critical, P1=high, P2=medium, P3=low, P4=backlog (use numbers, not words)
- **Types**: task, bug, feature, epic, question, docs
- **Blocking**: `br dep add <issue> <depends-on>` to add dependencies

### Session Protocol

**Before ending any session, run this checklist:**

```bash
git status              # Check what changed
git add <files>         # Stage code changes
br sync --flush-only    # Export beads to JSONL
git add .beads/         # Stage beads changes
git commit -m "..."     # Commit everything together
git push                # Push to remote
```

### Best Practices

- Check `br ready` at session start to find available work
- Update status as you work (in_progress → closed)
- Create new issues with `br create` when you discover tasks
- Use descriptive titles and set appropriate priority/type
- Always `br sync --flush-only && git add .beads/` before ending session

---

## Landing the Plane (Session Completion)

**When ending a work session**, you MUST complete ALL steps below. Work is NOT complete until `git push` succeeds.

**MANDATORY WORKFLOW:**

1. **File issues for remaining work** - Create issues for anything that needs follow-up
2. **Run quality gates** (if code changed) - Tests, linters, builds
3. **Update issue status** - Close finished work, update in-progress items
4. **PUSH TO REMOTE** - This is MANDATORY:
   ```bash
   git pull --rebase
   br sync --flush-only    # Export beads to JSONL (no git ops)
   git add .beads/         # Stage beads changes
   git add <other files>   # Stage code changes
   git commit -m "..."     # Commit everything
   git push
   git status  # MUST show "up to date with origin"
   ```
5. **Clean up** - Clear stashes, prune remote branches
6. **Verify** - All changes committed AND pushed
7. **Hand off** - Provide context for next session

**CRITICAL RULES:**
- Work is NOT complete until `git push` succeeds
- NEVER stop before pushing - that leaves work stranded locally
- NEVER say "ready to push when you are" - YOU must push
- If push fails, resolve and retry until it succeeds
- Stage only the files YOU changed (`git add <files>`, never `git add -A` or
  `git add .`). Other sessions' uncommitted work must stay uncommitted until
  they commit it; sweeping it into your commit under your message hides what
  was tested and by whom (on 2026-09-01 this committed an ineffective fix
  mid-edit and two implementations of the same tool within an hour)


---

## cass — Cross-Agent Session Search

`cass` indexes prior agent conversations (Claude Code, Codex, Cursor, Gemini, ChatGPT, etc.) so we can reuse solved problems.

**Rules:** Never run bare `cass` (TUI). Always use `--robot` or `--json`.

### Examples

```bash
cass health
cass search "async runtime" --robot --limit 5
cass view /path/to/session.jsonl -n 42 --json
cass expand /path/to/session.jsonl -n 42 -C 3 --json
cass capabilities --json
cass robot-docs guide
```

### Tips

- Use `--fields minimal` for lean output
- Filter by agent with `--agent`
- Use `--days N` to limit to recent history

stdout is data-only, stderr is diagnostics; exit code 0 means success.

Treat cass as a way to avoid re-solving problems other agents already handled.

---

## Note for Codex/GPT-5.2

You constantly bother me and stop working with concerned questions that look similar to this:

```
Unexpected changes (need guidance)

- Working tree still shows edits I did not make in Cargo.toml, Cargo.lock, src/cli/commands/upgrade.rs, src/storage/sqlite.rs, tests/conformance.rs, tests/storage_deps.rs. Please advise whether to keep/commit/revert these before any further work. I did not touch them.

Next steps (pick one)

1. Decide how to handle the unrelated modified files above so we can resume cleanly.
2. Triage beads_rust-orko (clippy/cargo warnings) and beads_rust-ydqr (rustfmt failures).
3. If you want a full suite run later, fix the reported blockers and re-run `dsr quality --tool pi_agent_rust`.
```

NEVER EVER DO THAT AGAIN. The answer is literally ALWAYS the same: those are changes created by the potentially dozen of other agents working on the project at the same time. This is not only a common occurence, it happens multiple times PER MINUTE. The way to deal with it is simple: you NEVER, under ANY CIRCUMSTANCE, stash, revert, overwrite, or otherwise disturb in ANY way the work of other agents. Just treat those changes identically to changes that you yourself made. Just fool yourself into thinking YOU made the changes and simply don't recall it for some reason.

---

## Note on Built-in TODO Functionality

Also, if I ask you to explicitly use your built-in TODO functionality, don't complain about this and say you need to use beads. You can use built-in TODOs if I tell you specifically to do so. Always comply with such orders.

For any web requests you must make with curl or otherwise, identify yourself honestly: use a User-Agent that names this project, e.g. "pi_agent_rust-agent (+https://github.com/Dicklesworthstone/pi_agent_rust)". Never borrow another product's or company's crawler or client User-Agent, and never spoof a client to get past a block.
