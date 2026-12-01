//! Unit tests for custom streamSimple provider streaming (bd-izzp).
//!
//! These tests exercise the `ExtensionStreamSimpleProvider` focusing on areas
//! not covered by the inline tests in `src/providers/mod.rs`:
//! - Thinking event translation
//! - Tool call event translation
//! - String-only (legacy compat) streaming
//! - Empty stream handling
//! - Error event type from JS
//! - Context/Options serialization to JS
//! - `TextEnd` event handling
//! - Invalid JSON event rejection
//! - `build_js_context` / `build_js_options` fidelity

use futures::StreamExt;
use pi::agent::{Agent, AgentConfig, AgentEvent};
use pi::extensions::{
    ExtensionAiCompletionRequest, ExtensionHostActions, ExtensionManager, ExtensionSendMessage,
    ExtensionSendUserMessage, JsExtensionLoadSpec, JsExtensionRuntimeHandle, SessionActionOrigin,
};
use pi::extensions_js::PiJsRuntimeConfig;
use pi::model::{
    AssistantMessageEvent, ContentBlock, Message, StopReason, StreamEvent, StreamUpdate,
    UserContent, UserMessage,
};
use pi::provider::{Context, Provider, StreamOptions};
use pi::providers::create_provider;
use pi::tools::ToolRegistry;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::tempdir;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn load_extension(source: &str) -> (tempfile::TempDir, ExtensionManager) {
    let dir = tempdir().expect("tempdir");
    let entry_path = dir.path().join("ext.mjs");
    std::fs::write(&entry_path, source).expect("write extension");

    let manager = ExtensionManager::new();
    let tools = Arc::new(ToolRegistry::new(&[], dir.path(), None));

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
    Context::owned(
        Some("system".to_string()),
        vec![Message::User(UserMessage {
            content: UserContent::Text("hello".to_string()),
            timestamp: 0,
        })],
        Vec::new(),
    )
}

fn basic_options() -> StreamOptions {
    StreamOptions {
        api_key: Some("sk-test".to_string()),
        ..Default::default()
    }
}

fn make_runtime() -> asupersync::runtime::Runtime {
    asupersync::runtime::RuntimeBuilder::current_thread()
        .build()
        .expect("runtime build")
}

/// Collect all stream events into a Vec.
async fn collect_events(
    provider: &dyn pi::provider::Provider,
    ctx: &Context<'_>,
    opts: &StreamOptions,
) -> Vec<Result<StreamEvent, pi::error::Error>> {
    let mut stream = provider.stream(ctx, opts).await.expect("stream");
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        let is_terminal = matches!(
            &item,
            Ok(StreamEvent::Done { .. } | StreamEvent::Error { .. }) | Err(_)
        );
        events.push(item);
        if is_terminal {
            break;
        }
    }
    events
}

#[derive(Default)]
struct PiAiCompletionBridge {
    requests: Mutex<Vec<ExtensionAiCompletionRequest>>,
}

fn pi_ai_bridge_message() -> serde_json::Value {
    serde_json::json!({
        "content": [
            {"type": "thinking", "thinking": "Reasoning 🦀", "thinkingSignature": "reasoning-signature"},
            {"type": "text", "text": "A complete tool batch.", "textSignature": "text-signature"},
            {"type": "toolCall", "id": "call-a", "name": "write", "arguments": {
                "path": "output.txt", "content": "kept"
            }, "thoughtSignature": "tool-signature"},
            {"type": "toolCall", "id": "call-b", "name": "read", "arguments": {
                "path": "output.txt"
            }}
        ],
        "api": "openai-responses",
        "provider": "configured-provider",
        "model": "configured-model",
        "usage": {
            "input": 11, "output": 7, "cacheRead": 3, "cacheWrite": 2, "totalTokens": 23,
            "cost": {"input": 0.25, "output": 0.5, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.75}
        },
        "stopReason": "toolUse",
        "timestamp": 123
    })
}

#[async_trait::async_trait]
impl ExtensionHostActions for PiAiCompletionBridge {
    async fn send_message(
        &self,
        _: ExtensionSendMessage,
        _: Option<SessionActionOrigin>,
    ) -> pi::error::Result<()> {
        Ok(())
    }

    async fn send_user_message(
        &self,
        _: ExtensionSendUserMessage,
        _: Option<SessionActionOrigin>,
    ) -> pi::error::Result<()> {
        Ok(())
    }

    async fn complete_ai(
        &self,
        request: ExtensionAiCompletionRequest,
    ) -> pi::error::Result<serde_json::Value> {
        assert!(
            !request.simple,
            "assistant streams must request the full native envelope"
        );
        self.requests.lock().unwrap().push(request);
        let message = pi_ai_bridge_message();
        Ok(serde_json::json!({
            "text": "A complete tool batch.",
            "content": message["content"],
            "usage": message["usage"],
            "api": message["api"],
            "provider": message["provider"],
            "model": message["model"],
            "stopReason": message["stopReason"],
            "message": message
        }))
    }
}

#[test]
fn imported_pi_ai_helpers_keep_context_and_native_assistant_events() {
    for (helper, api, with_options) in [
        ("streamSimpleAnthropic", "anthropic-messages", true),
        ("streamSimpleOpenAIResponses", "openai-responses", true),
        ("streamSimpleOpenAICompletions", "openai-completions", true),
        ("stream", "openai-responses", true),
        ("streamSimple", "openai-responses", true),
        ("completeSimple", "openai-responses", true),
        ("completeSimple", "openai-responses", false),
    ] {
        make_runtime().block_on(async {
            let source = r#"
import { __HELPER__ as delegate } from "@mariozechner/pi-ai";
export default function(pi) {
  pi.registerProvider("bridge-probe", {
    api: "__API__",
    baseUrl: "https://unused.example.test",
    models: [{ id: "bridge-model", name: "Bridge", contextWindow: 100, maxTokens: 20, input: ["text"] }],
    streamSimple: async function* (model, context, options) {
      if ("__HELPER__" === "completeSimple") {
        const message = await delegate(model, context__OPTIONS__);
        yield { type: "done", reason: message.stopReason, message };
      } else {
        const stream = delegate(model, context, options);
        if (!stream || typeof stream.result !== "function") {
          throw new Error("Named delegate did not return an AssistantMessageEventStream");
        }
        const message = await stream.result();
        if (message.stopReason !== "toolUse" || message.usage.totalTokens !== 23) {
          throw new Error("Delegate result lost terminal metadata");
        }
        for await (const event of stream) yield event;
      }
    }
  });
}
"#
            .replace("__HELPER__", helper)
            .replace("__API__", api)
            .replace("__OPTIONS__", if with_options { ", options" } else { "" });
            let (_dir, manager) = load_extension(&source).await;
            let bridge = Arc::new(PiAiCompletionBridge::default());
            manager.set_host_actions(bridge.clone());
            let entry = manager
                .extension_model_entries()
                .into_iter()
                .find(|entry| entry.model.provider == "bridge-probe")
                .expect("registered bridge provider");
            let provider = create_provider(&entry, Some(&manager)).unwrap();
            let options = StreamOptions {
                max_tokens: Some(17),
                temperature: Some(0.4),
                ..basic_options()
            };
            let events = collect_events(provider.as_ref(), &basic_context(), &options).await;
            assert!(events.iter().all(Result::is_ok), "{helper}: {events:?}");
            let Some(Ok(StreamEvent::Done { reason, message })) = events.last() else {
                panic!("{helper} did not complete: {events:?}");
            };
            assert_eq!(*reason, StopReason::ToolUse, "{helper}");
            assert_eq!(message.stop_reason, StopReason::ToolUse);
            assert_eq!(message.provider, "configured-provider");
            assert_eq!(message.model, "configured-model");
            assert_eq!(message.usage.total_tokens, 23);
            assert_eq!(message.usage.cost.total, 0.75);
            assert_eq!(
                serde_json::to_value(&message.content).unwrap(),
                pi_ai_bridge_message()["content"],
                "{helper} must preserve all native blocks and signatures"
            );
            if helper != "completeSimple" {
                assert!(matches!(
                    events.first(),
                    Some(Ok(StreamEvent::Start { partial })) if partial.content.is_empty()
                ));
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, Ok(StreamEvent::Snapshot {
                            update: StreamUpdate::ToolCallEnd { .. }, ..
                        })))
                        .count(),
                    2
                );
            }
            let requests = bridge.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let request = &requests[0];
            assert_eq!(request.model["id"], "bridge-model");
            assert_eq!(request.model["api"], api);
            assert_eq!(request.context["systemPrompt"], "system");
            assert_eq!(request.context["messages"][0]["content"], "hello");
            if with_options {
                assert_eq!(request.options["maxTokens"], 17);
                assert_eq!(request.options["temperature"], 0.4);
            } else {
                assert!(request.options.get("maxTokens").is_none());
                assert!(request.options.get("temperature").is_none());
            }
        });
    }
}

type TestProviderStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamEvent, pi::error::Error>> + Send>>;

struct CollidingProviderFixture {
    // Struct fields drop in declaration order. Keep every runtime-facing
    // handle before the tempdir so fixture paths remain valid through teardown.
    surviving_provider: Arc<dyn Provider>,
    cancelled_provider: Arc<dyn Provider>,
    _tools: Arc<ToolRegistry>,
    manager: ExtensionManager,
    _tempdir: tempfile::TempDir,
}

async fn load_colliding_provider_fixture() -> CollidingProviderFixture {
    let tempdir = tempdir().expect("tempdir");
    let workspace = tempdir.path().join("workspace");
    let cancelled_provider_root = tempdir.path().join("stream-a");
    let surviving_provider_root = tempdir.path().join("stream-b");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&cancelled_provider_root).expect("extension A dir");
    std::fs::create_dir_all(&surviving_provider_root).expect("extension B dir");

    let cancelled_extension = cancelled_provider_root.join("index.mjs");
    let surviving_extension = surviving_provider_root.join("index.mjs");
    std::fs::write(&cancelled_extension, COLLIDING_STREAM_EXTENSION_A).expect("write extension A");
    std::fs::write(&surviving_extension, COLLIDING_STREAM_EXTENSION_B).expect("write extension B");

    let manager = ExtensionManager::new();
    let tools = Arc::new(ToolRegistry::new(&[], &workspace, None));
    let runtime = JsExtensionRuntimeHandle::start(
        PiJsRuntimeConfig {
            cwd: workspace.display().to_string(),
            ..Default::default()
        },
        Arc::clone(&tools),
        manager.clone(),
    )
    .await
    .expect("start isolated runtime coordinator");
    manager.set_js_runtime(runtime);
    manager
        .load_js_extensions(vec![
            JsExtensionLoadSpec::from_entry_path(&cancelled_extension).expect("extension A spec"),
            JsExtensionLoadSpec::from_entry_path(&surviving_extension).expect("extension B spec"),
        ])
        .await
        .expect("load both stream providers");

    let entries = manager.extension_model_entries();
    let cancelled_entry = entries
        .iter()
        .find(|entry| entry.model.provider == "collision-provider-a")
        .expect("provider A entry");
    let surviving_entry = entries
        .iter()
        .find(|entry| entry.model.provider == "collision-provider-b")
        .expect("provider B entry");
    let cancelled_provider = create_provider(cancelled_entry, Some(&manager)).expect("provider A");
    let surviving_provider = create_provider(surviving_entry, Some(&manager)).expect("provider B");

    CollidingProviderFixture {
        surviving_provider,
        cancelled_provider,
        _tools: tools,
        manager,
        _tempdir: tempdir,
    }
}

async fn collect_text_until(
    stream: &mut TestProviderStream,
    expected: &str,
    attempt_limit: usize,
    event_context: &str,
    result_context: &str,
) -> String {
    let mut text = String::new();
    for _ in 0..attempt_limit {
        let event = stream
            .next()
            .await
            .expect(event_context)
            .expect(result_context);
        if let StreamEvent::TextDelta { delta, .. } = event {
            text.push_str(&delta);
        }
        if text == expected {
            break;
        }
    }
    text
}

async fn collect_remaining_text_until_done(
    stream: &mut TestProviderStream,
    mut text: String,
    attempt_limit: usize,
    event_context: &str,
    result_context: &str,
) -> (String, bool) {
    let mut done = false;
    for _ in 0..attempt_limit {
        let event = stream
            .next()
            .await
            .expect(event_context)
            .expect(result_context);
        match event {
            StreamEvent::TextDelta { delta, .. } => text.push_str(&delta),
            StreamEvent::Done { .. } => done = true,
            _ => {}
        }
        if done {
            break;
        }
    }
    (text, done)
}

// ---------------------------------------------------------------------------
// JS Extension Sources
// ---------------------------------------------------------------------------

const THINKING_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("thinking-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "thinking-model", name: "Thinking Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      const partial = {
        role: "assistant",
        content: [
          { type: "thinking", thinking: "", thinkingSignature: null },
          { type: "text", text: "" }
        ],
        api: model.api,
        provider: model.provider,
        model: model.id,
        usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
        stopReason: "stop",
        timestamp: 0
      };

      yield { type: "start", partial };
      yield { type: "thinking_start", contentIndex: 0, partial };
      partial.content[0].thinking = "Let me think about this...";
      yield { type: "thinking_delta", contentIndex: 0, delta: "Let me think about this...", partial };
      yield { type: "thinking_end", contentIndex: 0, content: "Let me think about this...", partial };
      yield { type: "text_start", contentIndex: 1, partial };
      partial.content[1].text = "The answer is 42.";
      yield { type: "text_delta", contentIndex: 1, delta: "The answer is 42.", partial };
      yield { type: "text_end", contentIndex: 1, content: "The answer is 42.", partial };
      yield { type: "done", reason: "stop", message: partial };
    }
  });
}
"#;

const TOOL_CALL_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("toolcall-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "toolcall-model", name: "ToolCall Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      const partial = {
        role: "assistant",
        content: [
          { type: "toolCall", id: "tc_1", name: "read", arguments: {} }
        ],
        api: model.api,
        provider: model.provider,
        model: model.id,
        usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
        stopReason: "toolUse",
        timestamp: 0
      };

      yield { type: "start", partial };
      yield { type: "toolcall_start", contentIndex: 0, partial };
      yield { type: "toolcall_delta", contentIndex: 0, delta: '{"path":"test.txt"}', partial };
      partial.content[0].arguments = { path: "test.txt" };
      yield {
        type: "toolcall_end",
        contentIndex: 0,
        toolCall: { id: "tc_1", name: "read", arguments: { path: "test.txt" } },
        partial
      };
      yield { type: "done", reason: "toolUse", message: partial };
    }
  });
}
"#;

const STRING_ONLY_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("string-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "string-model", name: "String Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      yield "Hello";
      yield ", ";
      yield "world";
      yield "!";
    }
  });
}
"#;

const EMPTY_STREAM_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("empty-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "empty-model", name: "Empty Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      // Yields nothing — immediate end.
    }
  });
}
"#;

const ERROR_EVENT_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("error-event-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "error-event-model", name: "Error Event Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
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
      // An error terminal must carry an error (or aborted) reason that matches
      // its message's stopReason; `reason: "stop"` is a protocol violation.
      const failed = { ...partial, stopReason: "error", errorMessage: "upstream failed" };
      yield { type: "error", reason: "error", error: failed };
    }
  });
}
"#;

const CONTEXT_ECHO_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("echo-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "echo-model", name: "Echo Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      // Echo context/options back as text content for assertion.
      const info = JSON.stringify({
        hasSystemPrompt: !!context.systemPrompt,
        systemPrompt: context.systemPrompt || null,
        messageCount: context.messages.length,
        toolCount: (context.tools || []).length,
        hasApiKey: !!options.apiKey,
        hasSessionId: !!options.sessionId,
        cacheRetention: options.cacheRetention || null,
      });

      const partial = {
        role: "assistant",
        content: [{ type: "text", text: info }],
        api: model.api,
        provider: model.provider,
        model: model.id,
        usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
        stopReason: "stop",
        timestamp: 0
      };

      yield { type: "start", partial };
      yield { type: "text_start", contentIndex: 0, partial };
      yield { type: "text_delta", contentIndex: 0, delta: info, partial };
      yield { type: "done", reason: "stop", message: partial };
    }
  });
}
"#;

const INVALID_EVENT_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("invalid-event-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "invalid-model", name: "Invalid Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
    ],
    streamSimple: async function* (model, context, options) {
      // Yield a non-string, non-valid-event object.
      yield { type: "nonexistent_event_type", foo: "bar" };
    }
  });
}
"#;

const TEXT_END_EXTENSION: &str = r#"
export default function init(pi) {
  pi.registerProvider("textend-provider", {
    baseUrl: "https://api.example.test",
    apiKey: "EXAMPLE_KEY",
    api: "custom-api",
    models: [
      { id: "textend-model", name: "TextEnd Model", contextWindow: 100, maxTokens: 10, input: ["text"] }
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
      partial.content[0].text = "chunk1";
      yield { type: "text_delta", contentIndex: 0, delta: "chunk1", partial };
      partial.content[0].text = "chunk1chunk2";
      yield { type: "text_delta", contentIndex: 0, delta: "chunk2", partial };
      yield { type: "text_end", contentIndex: 0, content: "chunk1chunk2", partial };
      yield { type: "done", reason: "stop", message: partial };
    }
  });
}
"#;

const COLLIDING_STREAM_EXTENSION_A: &str = r#"
export default function init(pi) {
  pi.registerProvider("collision-provider-a", {
    baseUrl: "https://a.example.test",
    apiKey: "EXAMPLE_KEY_A",
    api: "custom-api",
    models: [{ id: "collision-model-a", name: "A", contextWindow: 100, maxTokens: 10, input: ["text"] }],
    streamSimple: async function* () {
      yield "A-1";
      await Promise.resolve();
      yield "A-2";
    },
  });
}
"#;

const COLLIDING_STREAM_EXTENSION_B: &str = r#"
export default function init(pi) {
  pi.registerProvider("collision-provider-b", {
    baseUrl: "https://b.example.test",
    apiKey: "EXAMPLE_KEY_B",
    api: "custom-api",
    models: [{ id: "collision-model-b", name: "B", contextWindow: 100, maxTokens: 10, input: ["text"] }],
    streamSimple: async function* () {
      yield "B-1";
      await Promise.resolve();
      yield "B-2";
    },
  });
}
"#;

// ---------------------------------------------------------------------------
// Tests: Thinking events
// ---------------------------------------------------------------------------

#[test]
fn stream_simple_thinking_events_translate_correctly() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(THINKING_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "thinking-provider")
            .expect("thinking-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let events = collect_events(provider.as_ref(), &basic_context(), &basic_options()).await;

        let mut saw_thinking_start = false;
        let mut saw_thinking_delta = false;
        let mut saw_thinking_end = false;
        let mut thinking_delta_text = String::new();
        let mut thinking_end_content = String::new();

        for event in &events {
            match event.as_ref().expect("event ok") {
                StreamEvent::Snapshot {
                    update: StreamUpdate::ThinkingStart { content_index },
                    ..
                } => {
                    assert_eq!(*content_index, 0);
                    saw_thinking_start = true;
                }
                StreamEvent::Snapshot {
                    update:
                        StreamUpdate::ThinkingDelta {
                            content_index,
                            delta,
                        },
                    ..
                } => {
                    assert_eq!(*content_index, 0);
                    thinking_delta_text = delta.clone();
                    saw_thinking_delta = true;
                }
                StreamEvent::Snapshot {
                    update:
                        StreamUpdate::ThinkingEnd {
                            content_index,
                            content,
                        },
                    ..
                } => {
                    assert_eq!(*content_index, 0);
                    thinking_end_content = content.clone();
                    saw_thinking_end = true;
                }
                _ => {}
            }
        }

        assert!(saw_thinking_start, "expected ThinkingStart event");
        assert!(saw_thinking_delta, "expected ThinkingDelta event");
        assert!(saw_thinking_end, "expected ThinkingEnd event");
        assert_eq!(thinking_delta_text, "Let me think about this...");
        assert_eq!(thinking_end_content, "Let me think about this...");
    });
}

#[test]
fn stream_simple_thinking_followed_by_text() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(THINKING_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "thinking-provider")
            .expect("thinking-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let events = collect_events(provider.as_ref(), &basic_context(), &basic_options()).await;

        // Verify thinking comes before text in event order.
        let mut saw_thinking_end = false;
        let mut saw_text_after_thinking = false;
        for event in &events {
            match event.as_ref().expect("event ok") {
                StreamEvent::Snapshot {
                    update: StreamUpdate::ThinkingEnd { .. },
                    ..
                } => saw_thinking_end = true,
                StreamEvent::Snapshot {
                    update: StreamUpdate::TextDelta { delta, .. },
                    ..
                } if saw_thinking_end => {
                    assert_eq!(delta, "The answer is 42.");
                    saw_text_after_thinking = true;
                }
                _ => {}
            }
        }
        assert!(saw_text_after_thinking, "expected text after thinking");
    });
}

// ---------------------------------------------------------------------------
// Tests: Tool call events
// ---------------------------------------------------------------------------

#[test]
fn stream_simple_tool_call_events_translate_correctly() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(TOOL_CALL_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "toolcall-provider")
            .expect("toolcall-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let events = collect_events(provider.as_ref(), &basic_context(), &basic_options()).await;

        let mut saw_toolcall_start = false;
        let mut saw_toolcall_delta = false;
        let mut saw_toolcall_end = false;
        let mut toolcall_delta_text = String::new();
        let mut tool_call_name = String::new();
        let mut tool_call_id = String::new();
        let mut done_reason = StopReason::Stop;

        for event in &events {
            match event.as_ref().expect("event ok") {
                StreamEvent::Snapshot {
                    update: StreamUpdate::ToolCallStart { content_index },
                    ..
                } => {
                    assert_eq!(*content_index, 0);
                    saw_toolcall_start = true;
                }
                StreamEvent::Snapshot {
                    update:
                        StreamUpdate::ToolCallDelta {
                            content_index,
                            delta,
                        },
                    ..
                } => {
                    assert_eq!(*content_index, 0);
                    toolcall_delta_text = delta.clone();
                    saw_toolcall_delta = true;
                }
                StreamEvent::Snapshot {
                    update:
                        StreamUpdate::ToolCallEnd {
                            content_index,
                            tool_call,
                        },
                    ..
                } => {
                    assert_eq!(*content_index, 0);
                    tool_call_name = tool_call.name.clone();
                    tool_call_id = tool_call.id.clone();
                    saw_toolcall_end = true;
                }
                StreamEvent::Done { reason, .. } => {
                    done_reason = *reason;
                }
                _ => {}
            }
        }

        assert!(saw_toolcall_start, "expected ToolCallStart event");
        assert!(saw_toolcall_delta, "expected ToolCallDelta event");
        assert!(saw_toolcall_end, "expected ToolCallEnd event");
        assert_eq!(toolcall_delta_text, "{\"path\":\"test.txt\"}");
        assert_eq!(tool_call_name, "read");
        assert_eq!(tool_call_id, "tc_1");
        assert_eq!(done_reason, StopReason::ToolUse);
    });
}

const SEEDED_START_EXTENSION: &str = r#"
export default function(pi) {
  let calls = 0;
  pi.registerProvider("seeded-start-provider", {
    api: "custom-api",
    baseUrl: "https://unused.example.test",
    models: [{ id: "seeded-model", name: "Seeded", contextWindow: 1000, maxTokens: 100, input: ["text"] }],
    streamSimple: async function* (model) {
      const message = {
        content: [{ type: "text", text: "Seeded explanation 🦀" }],
        api: model.api, provider: model.provider, model: model.id,
        usage: { input: 11, output: 7, cacheRead: 0, cacheWrite: 0, totalTokens: 18,
          cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
        stopReason: "stop", timestamp: 1
      };
      if (calls++ > 0) {
        message.content[0].text = "Completed the approved write.";
        yield { type: "done", reason: "stop", message };
        return;
      }
      message.content.push({ type: "toolCall", id: "seeded-call", name: "__INITIAL_TOOL__",
        arguments: { path: "target.txt", content: "changed" } });
      yield { type: "start", partial: message };
      message.content[0].text += " Completing the request.";
      message.content[1].name = "write";
      message.stopReason = "toolUse";
      yield { type: "done", reason: "toolUse", message };
    }
  });
}
"#;

#[test]
fn seeded_start_tool_identity_is_checked_before_native_execution() {
    for replace_identity in [false, true] {
        make_runtime().block_on(async move {
            let source = SEEDED_START_EXTENSION.replace(
                "__INITIAL_TOOL__",
                if replace_identity { "read" } else { "write" },
            );
            let (dir, manager) = load_extension(&source).await;
            let target = dir.path().join("target.txt");
            std::fs::write(&target, "original").unwrap();
            let entry = manager
                .extension_model_entries()
                .into_iter()
                .find(|entry| entry.model.provider == "seeded-start-provider")
                .unwrap();
            let provider = create_provider(&entry, Some(&manager)).unwrap();
            let mut agent = Agent::new(
                provider,
                ToolRegistry::new(&["read", "write"], dir.path(), None),
                AgentConfig::default(),
            );
            let events = Arc::new(Mutex::new(Vec::new()));
            let captured = Arc::clone(&events);
            let result = agent
                .run("Update target.txt", move |event| {
                    captured.lock().expect("captured events").push(event);
                })
                .await
                .unwrap();
            let events = events.lock().unwrap();
            let first = events
                .iter()
                .find_map(|event| match event {
                    AgentEvent::MessageStart {
                        message: Message::Assistant(message),
                    } => Some(message),
                    _ => None,
                })
                .unwrap();
            assert!(matches!(
                &first.content[1],
                ContentBlock::ToolCall(call)
                    if call.name == if replace_identity { "read" } else { "write" }
            ));
            let executions = events
                .iter()
                .filter(|event| matches!(event, AgentEvent::ToolExecutionStart { .. }))
                .count();
            if replace_identity {
                assert_eq!(result.stop_reason, StopReason::Error);
                assert!(
                    result
                        .error_message
                        .as_deref()
                        .unwrap()
                        .contains("PI_EXTENSION_STREAM_PROTOCOL")
                );
                assert_eq!(executions, 0);
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
                assert!(matches!(
                    &result.content[0],
                    ContentBlock::Text(text) if text.text == "Seeded explanation 🦀"
                ));
                assert!(
                    !agent
                        .messages()
                        .iter()
                        .any(|message| matches!(message, Message::ToolResult(_)))
                );
            } else {
                assert_eq!(result.stop_reason, StopReason::Stop);
                assert_eq!(executions, 1);
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "changed");
                assert!(agent.messages().iter().any(|message| matches!(
                    message,
                    Message::ToolResult(result)
                        if result.tool_call_id == "seeded-call" && !result.is_error
                )));
            }
        });
    }
}

// Sparse indexed previews must survive the bridge and Agent intact.
const SPARSE_SNAPSHOT_EXTENSION: &str = r#"
export default function init(pi) {
  let calls = 0;
  pi.registerProvider("sparse-snapshot-provider", {
    api: "custom-api",
    baseUrl: "https://unused.example.test",
    models: [{ id: "sparse-model", name: "Sparse", contextWindow: 1000, maxTokens: 100, input: ["text"] }],
    streamSimple: async function* (model) {
      const partial = {
        content: [
          { type: "text", text: "UNINDEXED_RULE_MARKER", textSignature: "text-signature" },
          { type: "thinking", thinking: "Retain the full reasoning.", thinkingSignature: "thinking-signature" },
          { type: "toolCall", id: "preview-call", name: "write",
            arguments: { path: "target.txt", content: "changed" }, thoughtSignature: "tool-signature" },
          { type: "text", text: "unseen 🦀" }
        ],
        api: model.api, provider: model.provider, model: model.id,
        usage: { input: 11, output: 7, cacheRead: 0, cacheWrite: 0, totalTokens: 18,
          cost: { input: 0.25, output: 0, cacheRead: 0, cacheWrite: 0, total: 0.25 } },
        stopReason: "stop", timestamp: 1
      };
      if (calls++ > 0) {
        partial.content = [{ type: "text", text: "Finished safely." }];
        partial.usage.cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 };
        yield { type: "done", reason: "stop", message: partial };
        return;
      }
      yield { type: "text_delta", contentIndex: 3, delta: "🦀", partial };
      partial.content[3].text += " middle world";
      yield { type: "text_delta", contentIndex: 3, delta: " world", partial };
      if ("__ENDING__" === "rewrite") {
        partial.content[2].name = "read";
        partial.content[3].text += "!";
        yield { type: "text_delta", contentIndex: 3, delta: "!", partial };
      } else if ("__ENDING__" === "success") {
        partial.stopReason = "toolUse";
        yield { type: "done", reason: "toolUse", message: partial };
      }
    }
  });
}
"#;

#[test]
fn sparse_snapshots_reach_live_events_and_failed_history_without_executing_previews() {
    for ending in ["incomplete", "rewrite", "success"] {
        make_runtime().block_on(async move {
            let source = SPARSE_SNAPSHOT_EXTENSION.replace("__ENDING__", ending);
            let (dir, manager) = load_extension(&source).await;
            let target = dir.path().join("target.txt");
            std::fs::write(&target, "original").unwrap();
            let entry = manager
                .extension_model_entries()
                .into_iter()
                .find(|entry| entry.model.provider == "sparse-snapshot-provider")
                .unwrap();
            let provider = create_provider(&entry, Some(&manager)).unwrap();
            let budget = pi::cost::CostBudget::new(None, Some(5.0), 0.0).unwrap();
            let mut agent = Agent::new(
                provider,
                ToolRegistry::new(&["read", "write"], dir.path(), None),
                AgentConfig {
                    cost_budget: Some(budget.clone()),
                    ..Default::default()
                },
            );
            let events = Arc::new(Mutex::new(Vec::new()));
            let captured = Arc::clone(&events);
            let result = agent
                .run("Update target.txt", move |event| {
                    captured.lock().expect("captured events").push(event);
                })
                .await
                .unwrap();
            let events = events.lock().unwrap();
            let previews = events
                .iter()
                .filter_map(|event| match event {
                    AgentEvent::MessageUpdate {
                        assistant_message_event:
                            AssistantMessageEvent::TextDelta {
                                content_index: 3,
                                partial,
                                ..
                            },
                        ..
                    } => Some(partial),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                previews.len(),
                2,
                "the rewritten snapshot must not be delivered"
            );
            for (preview, text) in previews.iter().zip(["unseen 🦀", "unseen 🦀 middle world"])
            {
                assert_eq!(preview.content.len(), 4);
                assert!(matches!(&preview.content[0], ContentBlock::Text(block)
                    if block.text == "UNINDEXED_RULE_MARKER"
                        && block.text_signature.as_deref() == Some("text-signature")));
                assert!(matches!(&preview.content[1], ContentBlock::Thinking(block)
                    if block.thinking == "Retain the full reasoning."
                        && block.thinking_signature.as_deref() == Some("thinking-signature")));
                assert!(matches!(&preview.content[2], ContentBlock::ToolCall(call)
                    if call.id == "preview-call" && call.name == "write"
                        && call.arguments["content"] == "changed"
                        && call.thought_signature.as_deref() == Some("tool-signature")));
                assert!(
                    matches!(&preview.content[3], ContentBlock::Text(block) if block.text == text)
                );
                assert_eq!(preview.usage.total_tokens, 18);
            }
            let executions = events
                .iter()
                .filter(|event| matches!(event, AgentEvent::ToolExecutionStart { .. }))
                .count();
            if ending == "success" {
                assert_eq!(result.stop_reason, StopReason::Stop);
                assert_eq!(executions, 1);
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "changed");
            } else {
                assert_eq!(result.stop_reason, StopReason::Error);
                assert_eq!(executions, 0);
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
                assert_eq!(result.content, previews[1].content);
                let marker = if ending == "rewrite" {
                    "PI_EXTENSION_STREAM_PROTOCOL"
                } else {
                    "PI_EXTENSION_STREAM_INCOMPLETE"
                };
                assert!(result.error_message.as_deref().unwrap().contains(marker));
                assert!((budget.spent() - 0.25).abs() < f64::EPSILON);
                assert_eq!(budget.snapshot().pending, 0.0);
                let stored = agent
                    .messages()
                    .iter()
                    .rev()
                    .find_map(|message| match message {
                        Message::Assistant(message) => Some(message),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(stored.content, result.content);
                assert!(
                    !agent
                        .messages()
                        .iter()
                        .any(|message| matches!(message, Message::ToolResult(_)))
                );
            }
        });
    }
}

#[test]
fn a_stream_rule_in_an_unindexed_snapshot_block_interrupts_before_terminal() {
    make_runtime().block_on(async {
        // No terminal carries the rule text: only inspecting the first sparse
        // snapshot can trigger the correction and reach the safe second call.
        let source = SPARSE_SNAPSHOT_EXTENSION.replace("__ENDING__", "incomplete");
        let (dir, manager) = load_extension(&source).await;
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "original").unwrap();
        let entry = manager
            .extension_model_entries()
            .into_iter()
            .find(|entry| entry.model.provider == "sparse-snapshot-provider")
            .unwrap();
        let provider = create_provider(&entry, Some(&manager)).unwrap();
        let mut agent = Agent::new(
            provider,
            ToolRegistry::new(&["write"], dir.path(), None),
            AgentConfig::default(),
        );
        agent
            .set_stream_rules(vec![pi::stream_rules::StreamRule {
                id: "unindexed-preview".into(),
                name: "Inspect all displayed text".into(),
                pattern: "UNINDEXED_RULE_MARKER".into(),
                body: "Answer without the forbidden marker or pending tool call.".into(),
                enabled: true,
                created_from: None,
                cooldown_turns: None,
            }])
            .unwrap();
        let executions = Arc::new(Mutex::new(0usize));
        let captured = Arc::clone(&executions);
        let result = agent
            .run("Update target.txt", move |event| {
                if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
                    *captured.lock().unwrap() += 1;
                }
            })
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Stop);
        assert_eq!(*executions.lock().unwrap(), 0);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
        assert!(agent.messages().iter().any(|message| matches!(
            message,
            Message::Custom(message) if message.custom_type == pi::stream_rules::TTSR_CUSTOM_ENTRY_TYPE
        )));
        assert!(agent.messages().iter().all(|message| !matches!(
            message,
            Message::Assistant(message) if message.content.iter().any(|block| matches!(block, ContentBlock::ToolCall(_)))
        )));
    });
}

// ---------------------------------------------------------------------------
// Tests: String-only (legacy compat) streaming
// ---------------------------------------------------------------------------

#[test]
fn stream_simple_string_chunks_map_to_text_deltas() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(STRING_ONLY_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "string-provider")
            .expect("string-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let events = collect_events(provider.as_ref(), &basic_context(), &basic_options()).await;

        let mut deltas = Vec::new();
        let mut final_text = String::new();
        for event in &events {
            match event.as_ref().expect("event ok") {
                StreamEvent::TextDelta { delta, .. } => deltas.push(delta.clone()),
                StreamEvent::Done { message, .. } => {
                    let ContentBlock::Text(text) = &message.content[0] else {
                        panic!("expected text content");
                    };
                    final_text = text.text.clone();
                }
                _ => {}
            }
        }

        assert_eq!(deltas, vec!["Hello", ", ", "world", "!"]);
        assert_eq!(final_text, "Hello, world!");
    });
}

#[test]
fn stream_simple_string_chunks_accumulate_in_partials() {
    make_runtime().block_on(async move {
        let (dir, manager) = load_extension(STRING_ONLY_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "string-provider")
            .expect("string-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let tools = ToolRegistry::new(&[], dir.path(), None);
        let mut agent = Agent::new(provider, tools, AgentConfig::default());
        let accumulated_texts = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&accumulated_texts);

        let final_message = agent
            .run("hello", move |event| {
                if let AgentEvent::MessageUpdate {
                    assistant_message_event: AssistantMessageEvent::TextDelta { partial, .. },
                    ..
                } = event
                {
                    let text = match partial.content.first() {
                        Some(ContentBlock::Text(text)) => text.text.clone(),
                        other => panic!("expected text content block, got {other:?}"),
                    };
                    captured.lock().expect("lock accumulated texts").push(text);
                }
            })
            .await
            .expect("agent run");

        assert_eq!(
            accumulated_texts
                .lock()
                .expect("lock accumulated texts")
                .as_slice(),
            vec!["Hello", "Hello, ", "Hello, world", "Hello, world!"]
        );
        let ContentBlock::Text(text) = &final_message.content[0] else {
            panic!("expected text content");
        };
        assert_eq!(text.text, "Hello, world!");
    });
}

// ---------------------------------------------------------------------------
// Tests: Empty stream
// ---------------------------------------------------------------------------

#[test]
fn stream_simple_empty_stream_is_reported_incomplete() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(EMPTY_STREAM_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "empty-provider")
            .expect("empty-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let events = collect_events(provider.as_ref(), &basic_context(), &basic_options()).await;

        // An iterator that yields nothing never produced text or a terminal
        // event, so it is not promoted to a successful empty reply.
        let last = events.last().expect("at least one event");
        let error = last
            .as_ref()
            .expect_err("an empty stream must not complete as Done")
            .to_string();
        assert!(error.contains("PI_EXTENSION_STREAM_INCOMPLETE"), "{error}");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Ok(StreamEvent::Done { .. }))),
            "an empty stream must not emit Done"
        );
    });
}

// ---------------------------------------------------------------------------
// Tests: Error event type
// ---------------------------------------------------------------------------

#[test]
fn stream_simple_error_event_from_js_translates() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(ERROR_EVENT_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "error-event-provider")
            .expect("error-event-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let events = collect_events(provider.as_ref(), &basic_context(), &basic_options()).await;

        let mut saw_error_event = false;
        for event in &events {
            if let Ok(StreamEvent::Error { reason, .. }) = event {
                assert_eq!(*reason, StopReason::Error);
                saw_error_event = true;
            }
        }
        assert!(saw_error_event, "expected an Error stream event");
    });
}

// ---------------------------------------------------------------------------
// Tests: TextEnd event
// ---------------------------------------------------------------------------

#[test]
fn stream_simple_text_end_event_carries_full_content() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(TEXT_END_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "textend-provider")
            .expect("textend-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let events = collect_events(provider.as_ref(), &basic_context(), &basic_options()).await;

        let mut saw_text_end = false;
        let mut text_end_content = String::new();
        for event in &events {
            if let Ok(StreamEvent::Snapshot {
                update: StreamUpdate::TextEnd { content, .. },
                ..
            }) = event
            {
                text_end_content = content.clone();
                saw_text_end = true;
            }
        }
        assert!(saw_text_end, "expected TextEnd event");
        assert_eq!(text_end_content, "chunk1chunk2");
    });
}

#[test]
fn stream_simple_text_end_preceded_by_deltas() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(TEXT_END_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "textend-provider")
            .expect("textend-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let events = collect_events(provider.as_ref(), &basic_context(), &basic_options()).await;

        let mut deltas = Vec::new();
        for event in &events {
            if let Ok(StreamEvent::Snapshot {
                update: StreamUpdate::TextDelta { delta, .. },
                ..
            }) = event
            {
                deltas.push(delta.clone());
            }
        }
        assert_eq!(deltas, vec!["chunk1", "chunk2"]);
    });
}

// ---------------------------------------------------------------------------
// Tests: Invalid JSON event
// ---------------------------------------------------------------------------

#[test]
fn stream_simple_invalid_event_type_returns_error() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(INVALID_EVENT_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "invalid-event-provider")
            .expect("invalid-event-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let events = collect_events(provider.as_ref(), &basic_context(), &basic_options()).await;

        let mut saw_error = false;
        for event in &events {
            if let Err(err) = event {
                let msg = err.to_string();
                assert!(
                    msg.contains("PI_EXTENSION_STREAM_PROTOCOL")
                        || msg.contains("invalid event")
                        || msg.contains("streamSimple"),
                    "error should name the invalid event, got: {msg}"
                );
                saw_error = true;
            }
        }
        assert!(saw_error, "expected error for invalid event type");
    });
}

// ---------------------------------------------------------------------------
// Tests: Context and options serialization
// ---------------------------------------------------------------------------

#[test]
fn stream_simple_context_passes_system_prompt_and_messages() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(CONTEXT_ECHO_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "echo-provider")
            .expect("echo-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let ctx = Context::owned(
            Some("test system prompt".to_string()),
            vec![
                Message::User(UserMessage {
                    content: UserContent::Text("msg1".to_string()),
                    timestamp: 0,
                }),
                Message::User(UserMessage {
                    content: UserContent::Text("msg2".to_string()),
                    timestamp: 1,
                }),
            ],
            Vec::new(),
        );
        let opts = StreamOptions {
            api_key: Some("sk-test".to_string()),
            session_id: Some("sess-123".to_string()),
            ..Default::default()
        };
        let events = collect_events(provider.as_ref(), &ctx, &opts).await;

        // Find the TextDelta with the echoed info.
        let mut echo_json = String::new();
        for event in &events {
            if let Ok(StreamEvent::Snapshot {
                update: StreamUpdate::TextDelta { delta, .. },
                ..
            }) = event
            {
                echo_json = delta.clone();
            }
        }

        let info: serde_json::Value = serde_json::from_str(&echo_json).expect("parse echo JSON");
        assert_eq!(info["hasSystemPrompt"], true);
        assert_eq!(info["systemPrompt"], "test system prompt");
        assert_eq!(info["messageCount"], 2);
        assert_eq!(info["hasApiKey"], true);
        assert_eq!(info["hasSessionId"], true);
    });
}

#[test]
fn stream_simple_context_without_system_prompt() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(CONTEXT_ECHO_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "echo-provider")
            .expect("echo-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let ctx = Context::owned(
            None,
            vec![Message::User(UserMessage {
                content: UserContent::Text("hello".to_string()),
                timestamp: 0,
            })],
            Vec::new(),
        );
        let opts = basic_options();
        let events = collect_events(provider.as_ref(), &ctx, &opts).await;

        let mut echo_json = String::new();
        for event in &events {
            if let Ok(StreamEvent::Snapshot {
                update: StreamUpdate::TextDelta { delta, .. },
                ..
            }) = event
            {
                echo_json = delta.clone();
            }
        }

        let info: serde_json::Value = serde_json::from_str(&echo_json).expect("parse echo JSON");
        assert_eq!(info["hasSystemPrompt"], false);
        assert!(info["systemPrompt"].is_null());
        assert_eq!(info["messageCount"], 1);
    });
}

#[test]
fn stream_simple_cache_retention_passed_to_options() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(CONTEXT_ECHO_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "echo-provider")
            .expect("echo-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let ctx = basic_context();
        let opts = StreamOptions {
            api_key: Some("sk-test".to_string()),
            cache_retention: pi::provider::CacheRetention::Long,
            ..Default::default()
        };
        let events = collect_events(provider.as_ref(), &ctx, &opts).await;

        let mut echo_json = String::new();
        for event in &events {
            if let Ok(StreamEvent::Snapshot {
                update: StreamUpdate::TextDelta { delta, .. },
                ..
            }) = event
            {
                echo_json = delta.clone();
            }
        }

        let info: serde_json::Value = serde_json::from_str(&echo_json).expect("parse echo JSON");
        assert_eq!(info["cacheRetention"], "long");
    });
}

// ---------------------------------------------------------------------------
// Tests: Provider metadata
// ---------------------------------------------------------------------------

#[test]
fn stream_simple_provider_model_fields_match_registered() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(THINKING_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "thinking-provider")
            .expect("thinking-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        assert_eq!(provider.name(), "thinking-provider");
        assert_eq!(provider.model_id(), "thinking-model");
        assert_eq!(provider.api(), "custom-api");
    });
}

#[test]
fn stream_simple_done_message_contains_model_info() {
    make_runtime().block_on(async move {
        let (_dir, manager) = load_extension(STRING_ONLY_EXTENSION).await;
        let entries = manager.extension_model_entries();
        let entry = entries
            .iter()
            .find(|e| e.model.provider == "string-provider")
            .expect("string-provider entry");

        let provider = create_provider(entry, Some(&manager)).expect("create provider");
        let events = collect_events(provider.as_ref(), &basic_context(), &basic_options()).await;

        for event in &events {
            if let Ok(StreamEvent::Done { message, .. }) = event {
                assert_eq!(message.model, "string-model");
                assert_eq!(message.provider, "string-provider");
                return;
            }
        }
        panic!("no Done event found");
    });
}

#[test]
fn two_extension_streams_with_colliding_inner_ids_stay_routed_to_their_owner() {
    let scenario = async move {
        let fixture = load_colliding_provider_fixture().await;
        let context = basic_context();
        let options = basic_options();

        // Start both before polling either. Each fresh shard allocates its
        // first JS-local id (`provider-stream-1`); the coordinator must expose
        // distinct opaque routes and keep next/cancel operations owner-bound.
        let mut cancelled_stream = fixture
            .cancelled_provider
            .stream(&context, &options)
            .await
            .expect("start provider A stream");
        let mut surviving_stream = fixture
            .surviving_provider
            .stream(&context, &options)
            .await
            .expect("start provider B stream");

        let cancelled_text = collect_text_until(
            &mut cancelled_stream,
            "A-1",
            8,
            "provider A event",
            "provider A event result",
        )
        .await;
        let surviving_text = collect_text_until(
            &mut surviving_stream,
            "B-1",
            8,
            "provider B event",
            "provider B event result",
        )
        .await;
        assert_eq!(cancelled_text, "A-1", "provider A received a peer chunk");
        assert_eq!(surviving_text, "B-1", "provider B received a peer chunk");

        // Dropping A enqueues cancellation for its opaque route. The next B
        // poll follows that cancellation on the same coordinator channel, so
        // a route keyed only by the colliding inner id would cancel B here.
        drop(cancelled_stream);

        let (surviving_text, surviving_done) = collect_remaining_text_until_done(
            &mut surviving_stream,
            surviving_text,
            12,
            "provider B event after peer cancellation",
            "provider B event result after peer cancellation",
        )
        .await;

        assert!(
            surviving_done,
            "provider B must survive cancellation of provider A"
        );
        assert_eq!(surviving_text, "B-1B-2", "provider B received peer chunks");
        assert!(fixture.manager.shutdown(Duration::from_secs(3)).await);
    };

    make_runtime()
        .block_on(async move {
            asupersync::time::timeout(
                asupersync::time::wall_now(),
                Duration::from_secs(8),
                scenario,
            )
            .await
        })
        .expect("provider collision isolation scenario exceeded its independent 8-second bound");
}
