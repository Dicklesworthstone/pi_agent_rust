# RPC Protocol

Pi supports a headless RPC mode for integration with IDEs and other tools.

## Usage

Start Pi in RPC mode:
```bash
pi --mode rpc
```

Communication is via **JSON Lines** over stdin/stdout. Each line must be a valid JSON object.

Each input frame is limited to **128 MiB**, excluding its final LF (an optional
CR counts toward the limit). The stdin reader admits at most two unread frames
at a time and applies backpressure without dropping commands. A bounded final
frame is accepted at EOF even without a newline. The same frame limit applies
before parsing requests supplied to the in-process `rpc::run` API; its caller
owns the capacity of the input channel it supplies.

Oversized frames (`PI_RPC_INPUT_LIMIT`), invalid UTF-8 (`PI_RPC_INPUT_UTF8`), and
stdin read failures emit an unsuccessful `parse` response without a request ID
and close input admission. Pi drains and preserves already-accepted work,
including its terminal events, before returning the input error. No suffix of
a rejected frame is interpreted as another command. Ordinary JSON syntax or
command validation errors remain recoverable on the same connection. Attachment
and content limits below still apply independently.

## Message Format

### Request
```json
{
  "id": "req-1",
  "type": "command_name",
  "param": "value"
}
```

### Response
```json
{
  "id": "req-1",
  "type": "response",
  "command": "command_name",
  "success": true,
  "data": { ... },
  "error": "Error message if success is false"
}
```

### Events (Server-Sent)
```json
{
  "type": "event_name",
  "data": "..."
}
```

## Commands

### Chat

- **prompt**: Send a user message.
  - Params: `message` (string), `images` (optional array), `media` (optional array), or an exclusive `content` array; `streamingBehavior` ("steer" or "follow-up").
- **steer**: Interrupt current generation and steer.
  - Params: `message`, `images` (optional array), `media` (optional array), or an exclusive `content` array.
- **follow_up**: Queue a message to follow current turn.
  - Params: `message`, `images` (optional array), `media` (optional array), or an exclusive `content` array.
- **retry**: Rerun the last durable user turn, preserving its text, images, and media.
- **abort**: Stop generation or request cancellation of an active handoff.

Audio and video attachments use native content blocks in `media`. For example,
replace the example payload with the standard base64 encoding of your file:

```json
{
  "id": "clip-1",
  "type": "prompt",
  "message": "Describe this clip",
  "media": [
    {"type": "media", "mimeType": "video/mp4", "data": "YQ==", "name": "clip.mp4"}
  ]
}
```

When using separate attachment fields, `message` is required and can be empty
for an attachment-only turn. Images accept the public SDK shape
`{"data":"YQ==","mimeType":"image/png"}` as well as the existing shape:
`{"type":"image","source":{"type":"base64","mediaType":"image/png","data":"..."}}`.
The user message contains nonempty text first, then `images` in array order,
then `media` in array order. Empty attachment arrays behave like text-only input.

Use `content` to preserve arbitrary interleaving of text, images, audio, and
video. It cannot be combined with `message`, `images`, or `media`, including
null or empty values for those fields:

```json
{
  "id": "compare-1",
  "type": "prompt",
  "content": [
    {"type": "text", "text": "Listen to this first."},
    {"type": "media", "data": "YQ==", "mimeType": "audio/wav", "name": "voice.wav"},
    {"type": "image", "data": "Yg==", "mimeType": "image/png"},
    {"type": "text", "text": "Compare it with this frame."}
  ]
}
```

These payload bytes are illustrative; replace them with your encoded files.
Native content is literal: text whitespace and block order are retained, and
text does not invoke slash commands, prompt templates, or magic keywords.
Only user text/image/media blocks are accepted. The array must contain 1–256
blocks, including at most 32 audio/video blocks, and the normalized content
JSON must fit 64 MiB, counting text escaping, base64, metadata, and block syntax.
Native images require canonical standard base64 and an `image/*` MIME type,
with a 20 MiB decoded per-image limit. Direct SDK images in `images` also have
aggregate bounds of 256 native images and 64 MiB of encoded image payloads.

Each media item requires `type: "media"`, an `audio/*` or `video/*` `mimeType`,
and nonempty canonical standard base64 `data`; padding is optional. In an
exclusive `content` array, image and media `data` may instead be an issued
attachment reference as described below. `name` is
an optional source label, sanitized and bounded before entering session state.
URLs, file paths, and session-local blob references are not accepted as payloads.
Malformed media is rejected before acknowledgment, queue mutation, or session
recovery. The decoded per-file cap is `media.maxBytes` (64 MiB by default); RPC
also limits a command to 32 media items and 64 MiB of decoded media in total.

Both input forms work with `steer`, `follow_up`, and a streaming `prompt`
that specifies `streamingBehavior`. Accepted attachments survive automatic
retry and terminal queue recovery. Explicit `retry` preserves the original
structured block order, including attachment-only turns. Large payloads use
the session's content-addressed sidecar when saved and hydrate on resume.
Extension commands reject image/media attachments because their command
handlers have no attachment input path.

Gemini-family providers receive native audio/video input through their media
transport. Audio-capable OpenAI Chat Completions models with explicit audio
pricing (including `openai/gpt-audio-1.5`) receive WAV/MP3 as native audio and
return text. Other media uses the documented `[media omitted: ...]` placeholder.
Session and RPC message events retain the native content blocks. Native Chat
audio also enforces per-request transport bounds and requires detailed streamed
billing; see [model configuration](models.md#native-audio-with-openai-chat-completions).

### Bash commands

- **bash**: Execute a shell command with bounded output capture and history persistence.
  - Params: `command` (string).
- **abort_bash**: Request cancellation of the active foreground Bash command.

Send `bash` with a string `command`; only one Bash request can run at a time.
Send `abort_bash` to request cancellation while its response is pending:

```json
{"id":"shell-1","type":"bash","command":"make test"}
{"id":"stop-1","type":"abort_bash"}
```

`abort_bash` acknowledges the request, including when no command is active.
The terminal execution result arrives separately under the original `bash`
request ID. Already queued cancellation is checked before a `user_bash`
extension hook can run. Otherwise, that hook runs first and may supply the
result. An abort does not interrupt an already-running hook; the native
execution and cancellation guarantees below apply to the fallback runner.

A hook failure, timeout, malformed execution result, or unsupported
`operations` response returns an RPC error. It does not authorize a local
retry of the command: the hook may already have performed side effects.
Failed dispatch also stops later hooks from executing. Native execution
starts only after an unhandled hook dispatch.

Native RPC Bash uses the configured `shell_path` and `shell_command_prefix`
in Pi's runtime working directory, with the shared proxy and non-interactive
environment settings. Each request starts a fresh shell with piped output and
closed stdin; shell state does not persist between requests. It uses neither
PTY selection nor automatic background promotion. There is no implicit
120-second execution timeout for RPC Bash.

The runner checks cancellation between bounded output batches, so continuous
stdout or stderr cannot prevent an abort. Cancellation terminates the owned
process tree and retires its output readers. After the root shell exits, the
runner waits up to two seconds for output readers to reach EOF, then stops
them and preserves already-accepted output. `abort_bash` can also interrupt
that final drain. A descendant retaining an output descriptor cannot leave
the native reader running after the request completes.

`exitCode` describes the shell outcome; a nonzero exit still returns an RPC
response with `success: true`. `truncated` describes the displayed output
tail, which retains at most 2,000 lines or 1 MB. Capture limitations are
reported independently in the optional `capture` object:

| Field | Meaning |
| --- | --- |
| `outputComplete` | Whether all output readers finished before capture stopped. |
| `artifactTruncated` | Whether the retained output artifact reached its size cap. |
| `artifactError` | Artifact retention error, or `null`. |
| `artifactPath` | Retained partial artifact path, or `null`. |

For native execution, `fullOutputPath` is non-null only when a complete output
artifact accompanies a truncated display. An incomplete, capped, or failed
artifact is never advertised there. Normal complete capture omits `capture`.
For example, these response fields show that a zero exit and an untruncated
display can still accompany missing output:

```json
{
  "id": "shell-1",
  "type": "response",
  "command": "bash",
  "success": true,
  "data": {
    "exitCode": 0,
    "cancelled": false,
    "truncated": false,
    "fullOutputPath": null,
    "capture": {
      "outputComplete": false,
      "artifactTruncated": false,
      "artifactError": null,
      "artifactPath": null
    }
  }
}
```

The complete response also includes `output` and history persistence fields.
The server attempts to append the execution and its capture metadata to the
originating session's Bash history. `persisted`, `persistenceStatus`, and an
optional `persistenceWarning` report whether that history was saved; disabled
saving or an append/save failure does not change the command's exit status.
The Rust SDK exposes capture metadata as `RpcBashResult.capture`; responses
without the optional field deserialize with `capture: None`.

### Compact output and attachment retrieval

RPC output defaults to `full`, preserving the existing inline payload format.
Clients that understand attachment references can opt into `compact` output
while the connection is idle:

```json
{"id":"mode-1","type":"set_output_mode","mode":"compact"}
```

The successful response contains `data: {"mode":"compact"}`; `get_state`
also reports `outputMode`. Switching to either mode is rejected during a
streaming turn or context compaction, so a turn has one output format.
Use `{"type":"set_output_mode","mode":"full"}` to restore full output.

In compact mode, native image and media blocks in message history and
message-bearing events keep their type, MIME type, optional name, and position.
An admitted block replaces only its base64 `data` string with this object:

```json
{
  "type":"image",
  "mimeType":"image/png",
  "data":{
    "attachmentId":"rpc:...",
    "$piBlob":"sha256:...",
    "sizeBytes":3,
    "encoding":"base64"
  }
}
```

The IDs and digest above are placeholders: use the exact `attachmentId`
issued by this connection. `$piBlob` identifies the SHA-256 digest of the
decoded bytes; `encoding` is `base64` or `base64NoPad` and records the
original spelling. Identical decoded bytes share an attachment ID even when
their original padding differs. Text, signed thinking, tool arguments,
custom details, and other opaque JSON remain unchanged.

Compact `message_update` events use the delta-only assistant event shape:
incremental updates omit the cumulative `message` and `partial` snapshots.
Message start/end, turn end, agent end, and tool output events retain their
lifecycle fields and terminal results, with native attachment data projected
as above. Terminal assistant events retain their final assistant payload.
`get_messages` uses borrowed compact projections without first cloning the
complete encoded attachment strings. `get_fork_messages` keeps its existing
`{entryId, text}` user-message previews; constructing those previews also
avoids cloning attachment contents.

Retrieve an issued attachment in bounded chunks:

```json
{"id":"bytes-1","type":"get_attachment","attachmentId":"rpc:...","offset":0,"maxBytes":2}
```

For an illustrative three-byte payload, the response data can be:

```json
{
  "attachmentId":"rpc:...",
  "$piBlob":"sha256:...",
  "offset":0,
  "nextOffset":2,
  "bytesReturned":2,
  "sizeBytes":3,
  "data":"YWI=",
  "eof":false
}
```

Offsets and lengths count **decoded bytes**. The default `offset` is 0;
`maxBytes` defaults to 65,536 and must be between 1 and 1,048,576.
Each returned `data` chunk is independently encoded with standard padded
base64. Decode each chunk before concatenating its bytes, then request the
returned `nextOffset` until `eof` is true. Reading exactly at `sizeBytes`
returns an empty chunk with `eof: true`; reading beyond it is an error.

The connection retains at most 128 MiB of decoded attachments, with a
64 MiB per-attachment limit and at most 4,096 distinct attachments. It does
not evict issued references. When data is malformed, noncanonical, oversized,
or cannot fit in the catalog, the original inline string is preserved.
Clients must therefore accept either form of `data` in compact mode.
These bounds apply to retained attachment bytes, not every RPC frame or
total process memory, and do not increase the existing media input limits.

Issued IDs remain readable across output mode changes. They expire after
a successful `new_session`, `switch_session`, or `fork`, and when the RPC
connection closes. Failed or cancelled session transitions keep existing IDs
valid. Retrieval accepts issued IDs, not filesystem paths or bare digests.

### Reuse an attachment in another input

An exclusive `content` array in `prompt`, `steer`, or `follow_up` can reuse the
complete `data` reference object returned by this connection. This avoids
downloading the attachment and sending its base64 back over stdin. For example,
use the actual reference from a preceding compact history or event response:

```json
{
  "id":"reuse-1",
  "type":"prompt",
  "content":[
    {"type":"text","text":"Compare this frame with the earlier recording."},
    {
      "type":"image",
      "mimeType":"image/png",
      "data":{
        "attachmentId":"rpc:...",
        "$piBlob":"sha256:...",
        "sizeBytes":3,
        "encoding":"base64"
      }
    }
  ]
}
```

Copy all four reference fields unchanged. Unknown fields, unsupported encodings,
incorrect sizes or digests, expired IDs, and IDs from another connection are
rejected before prompt acknowledgement or queue mutation. Bare digests,
filesystem paths, URLs, and persistent session blob references do not grant
access. References are accepted only in native image/media blocks in `content`;
the separate `images` and `media` fields still require inline payloads.

Native inline blocks and reference blocks may be freely interleaved. Block
order, padding, text whitespace, and validated MIME/name metadata are preserved.
The `content` text remains literal user content, including a leading slash.
Reference reuse also works after switching output back to `full`, and in
streaming prompts with `streamingBehavior: "steer"` or `"follow-up"`.

References save transport bytes, not provider context or input capacity. Every
occurrence counts at its expanded base64 size toward the 64 MiB native-content
budget, including repeated references to the same blob. The normal image,
configured media, normalized JSON, and queue limits still apply. The server
checks the batch's expanded payload budget before constructing base64 copies.
Accepted inputs carry complete native bytes through queueing, retries, and
persistence; clearing the catalog later does not alter an already accepted
input. A new input using an expired reference is refused.

Compact output changes RPC serialization and retrieval. Native session loading,
provider requests, and extension payloads continue to use their complete
in-memory content; session resume still hydrates saved sidecar payloads.

### Session
- **new_session**: Start fresh.
  - Params: `parentSession` (optional path).
- **switch_session**: Load session file.
  - Params: `sessionPath`.
- **set_session_name**: Rename session.
  - Params: `name`.
- **export_html**: Export conversation.
  - Params: `outputPath`.
- **compact**: Trigger context compaction.
  - Params: `mode` (optional: `summary`, `aggressive`, or `shake`), `customInstructions` (optional), `reserveTokens` (optional), `keepRecentTokens` (optional).
- **handoff**: Generate and durably install a continuation brief in this session.
  - Params: `focus` (optional string, at most 4096 UTF-8 bytes, no NUL).
- **fork**: Fork from a message.
  - Params: `entryId`.
  - Success returns `{text, cancelled: false}` and, for a structured user
    message, `content`: the original ordered text/image/media blocks with
    their complete encoded payloads. `text` contains only editable prose.
    The selected message is excluded from the new history until the client
    explicitly resubmits it. Send the returned `content` through a structured
    `prompt` to retain attachments; sending only `text` loses them. A veto
    returns `{cancelled: true}` without changing the session or its draft.
- **checkpoint**: Mark a named restore point in the active session.
  - Params: `name` (optional, defaults to `"checkpoint"`), `note` (optional).
- **rewind**: Collapse session history back to a checkpoint using optimistic concurrency control while idle.
  - Params: `name` (optional; defaults to the latest checkpoint).
- **fresh**: Mint a fresh provider-cache session ID and reset stream bookkeeping without discarding transcript history.

### Interactive session hooks

`new_session`, `switch_session`, and `fork` keep control replies flowing while
extensions await interactive lifecycle hooks. Reply with
`extension_ui_response` or `ask_response`, preserving the original request
correlation; `abort` can interrupt a pending hook. Other commands consumed by a
hook wait receive a busy error, so they cannot block a later UI reply.
A competing mutation already waiting behind a fork is rejected if that wait
is aborted; the accepted fork still receives its own terminal response.

A before-hook veto returns a successful response with `cancelled: true`.
A before-hook error or timeout fails the command before session replacement.
An error or interruption in an after-hook emits this diagnostic and preserves
the already-committed transition's successful response:

```json
{"type":"session_transition_hook_error","id":"switch-1","command":"switch_session","phase":"after","committed":true,"error":"..."}
```

Treat the terminal response as the transition outcome. An abort after the
session change commits cannot roll it back. End-of-input dismisses unanswered
dialogs while allowing already-accepted noninteractive work to drain.

### Plan Mode & Goals

- **goal**: Inspect or mutate the active session objective (`op: "get"` works while busy or idle; lifecycle mutations require an idle session).
  - Params: `op` (`"get"`, `"set"`, `"clear"`, etc.) plus operation-specific goal fields.

Plan commands use the same guarded lifecycle as the SDK and require an idle
session, including no active Bash command. They never start a provider turn.

| Command | Parameters | Behavior |
|---|---|---|
| **get_plan** | None | Return the current `planMode`, complete `plan` text, and opaque `reviewId` when a proposal is pending. |
| **set_plan_mode** | `mode`: `"on"` (default) or `"off"` | Enter read-only planning or exit and remove the owned approved-plan prompt context. Other values and types are rejected. |
| **approve_plan** | `reviewId` from the displayed proposal | Approve that exact submission, install its text in the agent prompt, and checkpoint the decision. |
| **reject_plan** | `reviewId` from the displayed proposal | Reject that exact submission and keep mutations blocked while it is revised. |
| **save_plan** | None | Retry checkpoint persistence without repeating a decision. |
| **restore_plan** | None | Restore the selected branch's saved proposal for fresh review. Previously approved plans return to pending approval. |

Unknown payload fields are rejected before session recovery can mutate history.
Aliases such as `getPlan`, `get-plan`, `approvePlan`, and `restorePlan` normalize
to the canonical command names shown above.

Present the entire plan returned by `get_plan` and retain its `reviewId` while
awaiting the user's decision. Approval and rejection require that receipt;
fetching a newer receipt to process an older click would approve a different
submission. Receipts are scoped to the connection, session incarnation, and
exact live proposal. Same-text resubmission, session replacement, and recovery
all invalidate the old decision. Re-entering planning while a proposal is
pending also fails; explicitly reject or exit first.

```json
{"id":"plan-view","type":"get_plan"}
{"type":"response","id":"plan-view","command":"get_plan","success":true,"data":{"planMode":"pending_approval","plan":"The complete proposal shown to the user...","reviewId":"p1-opaque-review-id"}}
{"id":"plan-approve","type":"approve_plan","reviewId":"p1-opaque-review-id"}
```

Mutations return the state fields plus `changed` and `persistence`:

```json
{"planMode":"approved","plan":"The complete proposal shown to the user...","reviewId":null,"approved":true,"changed":true,"persistence":{"status":"saved"}}
```

`persistence.status` is `saved`, `memory_only`, `unchanged`, or `unconfirmed`.
An `unconfirmed` result includes `reason` and still means the live transition
already happened. Retry `save_plan` to flush it; do not repeat the approval.
`changed: false` on `save_plan` refers to the live decision, not whether saving
performed I/O. If the post-transition snapshot was unavailable, `stateError`
reports that separately while preserving a successful committed decision.

After a session is reopened, switched, or forked, call `restore_plan` when you
want to recover its saved checkpoint. Restore refuses an active proposal or
owned prompt pin. Saved pending and approved proposals return to pending
approval and require fresh review; off and planning checkpoints retain their
respective modes. Forks rebind the selected branch's copied checkpoints to their
own session identity without inheriting approval, including later forks of
older inherited history. Exiting or replacing a session removes only its owned
plan context; unrelated system instructions are retained.


### Manual compaction progress

```json
{"id":"compact-1","type":"compact","customInstructions":"Retain the decisions and unresolved failures"}
```

The optional `mode` selects the policy for this request:

| Mode | Behavior |
|------|----------|
| `summary` (default) | Summarize older context with the effective keep-recent window. |
| `aggressive` | Summarize with half that window, retaining the latest authored turn and safe tool boundaries. |
| `shake` | Keep older conversation text and replace bulky tool results with stubs using the native local compactor. |

`keepRecentTokens`, when supplied, is the base window before aggressive mode
halves it. None of these choices changes the session's automatic settings.
Native shake processing does not refresh credentials or call a summary model,
so it remains usable when that service is unavailable. Extension hooks still
receive `customInstructions` and can veto or replace the compaction; a hook
that explicitly calls a provider owns that additional work.

```json
{"id":"shake-1","type":"compact","mode":"shake"}
```

Unknown modes and non-string values, including `null`, are rejected before
admitting maintenance or changing the session.

An admitted `compact` request emits exactly one `manual_compaction_start` and
one `manual_compaction_end`, followed by its terminal `compact` response. This
pair is also emitted when there is too little history to compact. Rejected
requests, such as a request while the agent is busy, an invalid mode, or invalid
token overrides, do not start progress. Manual requests remain available when automatic
compaction is disabled and do not emit automatic compaction events.

```json
{"type":"manual_compaction_start"}
{"type":"manual_compaction_end","result":{"summary":"Retained decisions...","firstKeptEntryId":"entry-kept","tokensBefore":48000,"tokensAfter":12000,"details":{}},"aborted":false}
{"id":"compact-1","type":"response","command":"compact","success":true,"data":{"summary":"Retained decisions...","firstKeptEntryId":"entry-kept","tokensBefore":48000,"tokensAfter":12000,"details":{}}}
```

`manual_compaction_end.result` is present only after the resulting context has
been installed and, for persistent sessions, saved. A skipped pass instead has
`skipped: true`, `aborted: false`, and an explanatory `errorMessage`; treat this
as a completed no-op when dismissing progress. Failure has an `errorMessage`
without a result. Cancellation sets `aborted: true`. The final RPC response for
a skipped, failed, or cancelled request has `success: false`. No `agent_end` is
emitted for this maintenance operation.

While the summary is generated, `get_state` reports `isCompacting: true`, and
the dispatcher continues handling `abort`, state reads, and history reads.
Aborting before persistence leaves the original history intact. Once a save
begins, the operation finishes the durable transaction before replying. Closing
input drains an admitted request through its final response.

The SDK exposes the same progress through session subscribers and the
callback passed to `AgentSessionHandle::compact` or `shake`. A shake start has
`mode: "shake"`, and an aggressive start has `mode: "aggressive"`; a summary
start omits `mode`. Subprocess clients can use
`RpcTransportClient::compact_in_mode_with_events(ManualCompactionMode::Shake, None, callback)`
or `compact_with_events` for the default summary policy. Send cancellation
through `control_handle().abort()` while continuing to poll the compaction
request.

### In-place handoff

```json
{"id":"handoff-1","type":"handoff","focus":"Preserve the migration decisions and remaining failures"}
```

OMP's `customInstructions` is accepted in place of `focus`. A command that
sends both is rejected.

Handoff retains the session ID and file, the configured recent-context budget,
and the latest complete authored turn with its native attachments and tool
results. It uses the native privacy policy and extension hooks and persists a
validated candidate before installing it. Automatic compaction settings do not
disable this manual operation. If all history belongs to the retained span,
the command fails without calling the provider.

During generation `get_state` reports `isCompacting: true` and
`isStreaming: false`. The dispatcher continues accepting `abort`,
`extension_ui_response`, `get_state`, and history reads. New prompts, another
handoff, session mutations, `get_session_stats`, `export_html`, and queue-mode
changes are refused until maintenance finishes. A currently running foreground
bash command also prevents handoff admission.

The server emits `auto_compaction_start` with `reason: "handoff"`, followed by
`auto_compaction_end`, and then **one terminal response** to the original
request. There is no early success acknowledgement and no `agent_end` for this
operation. Successful response data has the compaction result shape:

```json
{
  "id":"handoff-1",
  "type":"response",
  "command":"handoff",
  "success":true,
  "data":{
    "summary":"Continuation brief...",
    "firstKeptEntryId":"entry-kept",
    "tokensBefore":48000,
    "tokensAfter":12000,
    "details":{"mode":"handoff"}
  }
}
```

`details` may contain additional native compaction metadata. Token values are
heuristic estimates. A malformed focus is rejected before session recovery or
provider work. Provider failure, empty synthesis, cancellation, an unsafe cut,
or a changed source returns `success: false` with `error` and `errorHints`.
There is no fallback summary. Persistence failures keep the native quarantine
and surface as failures; they never authorize a new provider turn.

An `abort` response only acknowledges the cancellation request. Continue
waiting for the original handoff's terminal response. Cancellation arriving
after durable installation may still yield success. Closing input drains an
already admitted handoff through its terminal response before shutdown.

### State & Config

- **get_state**: Get current model, settings, active context estimates, and `outputMode`.
  - `contextTokens` is always a non-negative integer estimated from the selected
    branch's active model messages. It excludes hidden pre-compaction and
    sibling history and is not cumulative provider usage.
  - `contextWindow` is the resolved model's positive context capacity, or `null`
    when unknown. Read these values at an idle boundary for context scheduling.
- **get_messages**: Get conversation history in the negotiated output mode.
- **get_session_stats**: Get cumulative token, cost, and message statistics for the active session.
- **get_last_assistant_text**: Return `{text}` for the most recent assistant message on the active branch.
- **get_fork_messages**: Get `{entryId, text}` previews of branchable user messages.
- **get_commands**: List available slash, prompt-template, skill, and extension commands (`{commands}`).
- **set_output_mode**: Negotiate `full` (default) or `compact` output while idle.
  - Params: `mode`.
- **get_attachment**: Read a bounded byte range from an issued attachment ID.
  - Params: `attachmentId`, `offset` (optional), `maxBytes` (optional).
- **get_available_models**: List models.
- **set_model**: Change model.
  - Params: `provider`, `modelId`.
- **cycle_model**: Advance to the next configured or scoped model.
- **set_thinking_level**: Set thinking budget.
  - Params: `level` ("off", "low", etc.).
- **cycle_thinking_level**: Advance to the next supported thinking level.
- **set_steering_mode**: "one-at-a-time" or "all".
- **set_follow_up_mode**: "one-at-a-time" or "all".
- **set_auto_compaction**: Enable or disable automatic context compaction.
  - Params: `enabled` (boolean).
- **set_auto_retry**: Enable or disable automatic transient-error retries.
  - Params: `enabled` (boolean).
- **abort_retry**: Cancel a pending automatic retry backoff.
- **mcp_reauth**: Re-authenticate an MCP server and refresh its tool catalog while idle.
  - Params: `server`, `clientId` (optional).
- **mcp_unauth**: Clear stored credentials for an MCP server and refresh its tool catalog while idle.
  - Params: `server`.

### Extension UI
- **extension_ui_response**: Reply to a pending extension UI request.
  - Params: echo the `requestGeneration` integer from the matching
    `extension_ui_request`, provide `requestId` (preferred) or legacy alias
    `id`, and include one of:
    - `confirmed` (boolean) for `confirm`
    - `value` (string/boolean depending on method) for `select`/`input`/`editor`
    - `cancelled` (`true`) to cancel

### Ask tool (requires `--tools ...,ask`)
- **ask_response**: Answer a pending `ask_request` event.
  - Params: `requestId` (or alias `id`), plus one of:
    - `answers`: array of `{questionId, selected: [labels], other?}` —
      `selected` holds chosen option labels (several when the question was
      `multi`); `other` carries a free-text answer instead.
    - `dismissed` (`true`) to cancel the whole request (the model sees a
      "user dismissed the question" tool error).
  - Reply: `{ "resolved": bool }` — `false` when the request already timed
    out (the tool waits `timeoutMs` from the event, then errors).

## Events

- `agent_start`: Agent started working.
- `text_delta`: Assistant text output chunk.
- `thinking_delta`: Assistant thinking output chunk.
- `tool_execution_start`: Tool execution started.
- `tool_execution_update`: Streaming tool output.
- `tool_execution_end`: Tool execution finished.
- `extension_ui_request`: Extension requested host UI interaction
  (confirm/select/input/editor/notify/etc.). Response-bearing events carry a
  `requestGeneration` correlation token; clients must echo it in
  `extension_ui_response` so a late response cannot resolve a newer request
  that reused the same public ID.
- `ask_request`: The ask tool needs the user to answer question cards.
  Carries `id`, `questions` (each `{id?, question, header?, options:
  [{label, description?}], recommended?, multi}`), and `timeoutMs`.
  Answer with the `ask_response` command.
- `ask_request_cancelled`: The wait for a published question ended before a
  client answer, including when an MCP server cancels its form. Carries the
  original `ask_request` `id`. Dismiss that card and any buffered copy with
  the same ID; other cards remain active. A late `ask_response` returns
  `resolved: false`. Normally answered cards do not emit this event.
- `agent_end`: Turn complete.
- `auto_retry_start` / `auto_retry_end`: Transient error retries.
- `auto_compaction_start` / `auto_compaction_end`: Auto-compaction status.
- `manual_compaction_start` / `manual_compaction_end`: User-requested
  compaction status, including skipped passes, failure, and cancellation.
- `extension_error`: Extension event dispatch/runtime error.
- `error`: Fatal process error (gh #217). Printed exactly once on stdout
  before a non-zero exit, in both `--mode rpc` and `--mode json`:
  `{"type":"error","phase":"startup","code":"auth.missing_api_key","message":"…","exit_code":1}`.
  `phase` is `startup` when the loop never opened (config/auth/state-dir
  failures) and `run` after it did; `code` is a stable family name
  (`config`, `session`, `provider`, `auth`, `tool`, `usage`, `extension`,
  `io`, `json`, `state_store`, `aborted`, `api`, `internal`) or one of the
  finer `auth.*` / `config.*` diagnostic codes (`auth.missing_api_key`,
  `auth.no_models_available`, `auth.invalid_api_key`, …). It is not a `response`
  envelope — there is no request to answer — so clients should treat it as
  a terminal event.
