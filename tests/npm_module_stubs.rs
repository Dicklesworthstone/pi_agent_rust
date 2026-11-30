//! Tests for npm package virtual modules (bd-3opk).
//!
//! Exercises supported adapters, including recursive file watching, and
//! verifies explicit failures for operations outside the `QuickJS` sandbox.
#![allow(clippy::needless_raw_string_hashes)]

mod common;

use pi::extensions::{
    ExtensionEventName, ExtensionManager, JsExtensionLoadSpec, JsExtensionRuntimeHandle,
};
use pi::extensions_js::PiJsRuntimeConfig;
use pi::tools::ToolRegistry;
use std::sync::Arc;
use std::time::Duration;

// ─── Helpers ────────────────────────────────────────────────────────────────

fn load_ext(harness: &common::TestHarness, source: &str) -> ExtensionManager {
    let cwd = harness.temp_dir().to_path_buf();
    let ext_entry_path = harness.create_file("extensions/stub_test.mjs", source.as_bytes());
    let spec = JsExtensionLoadSpec::from_entry_path(&ext_entry_path).expect("load spec");

    let manager = ExtensionManager::new();
    let tools = Arc::new(ToolRegistry::new(&[], &cwd, None));
    let js_config = PiJsRuntimeConfig {
        cwd: cwd.display().to_string(),
        ..Default::default()
    };

    let runtime = common::run_async({
        let manager = manager.clone();
        let tools = Arc::clone(&tools);
        async move {
            JsExtensionRuntimeHandle::start(js_config, tools, manager)
                .await
                .expect("start js runtime")
        }
    });
    manager.set_js_runtime(runtime);

    common::run_async({
        let manager = manager.clone();
        async move {
            manager
                .load_js_extensions(vec![spec])
                .await
                .expect("load extension");
        }
    });

    manager
}

fn eval_ext(imports: &str, js_expr: &str) -> String {
    let harness = common::TestHarness::new("npm_stub_test");
    let source = format!(
        r#"
{imports}

export default function activate(pi) {{
  pi.on("agent_start", (event, ctx) => {{
    let result;
    try {{
      result = String({js_expr});
    }} catch (e) {{
      result = "ERROR:" + e.message;
    }}
    return {{ result }};
  }});
}}
"#
    );
    let mgr = load_ext(&harness, &source);

    let response = common::run_async({
        let mgr2 = mgr.clone();
        async move {
            mgr2.dispatch_event_with_response(ExtensionEventName::AgentStart, None, 10000)
                .await
                .expect("dispatch agent_start")
        }
    });

    common::run_async({
        async move {
            let _ = mgr.shutdown(Duration::from_secs(3)).await;
        }
    });

    response
        .and_then(|v| v.get("result").and_then(|r| r.as_str()).map(String::from))
        .unwrap_or_else(|| "NO_RESPONSE".to_string())
}

// ─── chokidar ───────────────────────────────────────────────────────────────

#[test]
fn chokidar_import_default() {
    let result = eval_ext(
        r#"import chokidar from "chokidar";"#,
        r#"typeof chokidar.watch"#,
    );
    assert_eq!(result, "function");
}

#[test]
fn chokidar_import_named() {
    let result = eval_ext(r#"import { watch } from "chokidar";"#, r#"typeof watch"#);
    assert_eq!(result, "function");
}

#[test]
fn chokidar_watch_discovers_nested_files_and_closes() {
    let harness = common::TestHarness::new("chokidar_recursive_watch");
    harness.create_file("watched/top.ts", b"top");
    harness.create_file("watched/nested/child.ts", b"nested");
    harness.create_file("watched/node_modules/ignored.ts", b"ignored");
    let manager = load_ext(
        &harness,
        r#"
import { watch } from "chokidar";

export default function activate(pi) {
    pi.on("agent_start", async () => {
        const files = [];
        let watcher;
        await new Promise((resolve, reject) => {
            watcher = watch("watched", {
                cwd: process.cwd(),
                ignored: [/node_modules/],
                ignoreInitial: false,
                interval: 50,
            })
            .on("add", path => files.push(path))
            .on("error", reject)
            .on("ready", resolve);
        });
        const watched = watcher.getWatched();
        await watcher.close();
        return {
            files: files.sort(),
            watched,
            closed: watcher.closed,
            afterClose: watcher.getWatched(),
        };
    });
}
"#,
    );
    let response = common::run_async({
        let manager = manager.clone();
        async move {
            manager
                .dispatch_event_with_response(ExtensionEventName::AgentStart, None, 10000)
                .await
                .expect("dispatch watch event")
                .expect("watch event response")
        }
    });
    common::run_async(async move {
        let _ = manager.shutdown(Duration::from_secs(3)).await;
    });
    assert_eq!(
        response["files"],
        serde_json::json!(["watched/nested/child.ts", "watched/top.ts"])
    );
    assert_eq!(
        response["watched"]["watched"],
        serde_json::json!(["nested", "top.ts"])
    );
    assert_eq!(
        response["watched"]["watched/nested"],
        serde_json::json!(["child.ts"])
    );
    assert_eq!(response["closed"], serde_json::json!(true));
    assert_eq!(response["afterClose"], serde_json::json!({}));
}

#[test]
fn chokidar_rejects_unsupported_globs_and_options() {
    let result = eval_ext(
        r#"import { watch } from "chokidar";"#,
        r#"(() => {
            const cases = [
                ["**/*.ts", {}],
                [".", { ignored: ["**/node_modules/**"] }],
                [".", { binaryInterval: 300 }],
                [".", { followSymlinks: false }],
                [".", { ignorePermissionErrors: true }],
            ];
            return cases.every(([paths, options]) => {
                try {
                    watch(paths, options);
                    return false;
                } catch (error) {
                    return error.code === "ERR_PI_SHIM_UNSUPPORTED_OPERATION";
                }
            });
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn chokidar_closed_watcher_rejects_rearming() {
    let result = eval_ext(
        r#"import { watch } from "chokidar";"#,
        r#"(() => {
            let called = false;
            const watcher = watch([]).on("change", () => { called = true; });
            const closed = watcher.close();
            if (watcher.close() !== closed || !watcher.closed || called) return false;
            try {
                watcher.add(".");
                return false;
            } catch (error) {
                return error.code === "ERR_FS_WATCHER_CLOSED"
                    && Object.keys(watcher.getWatched()).length === 0;
            }
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── node-pty ───────────────────────────────────────────────────────────────

#[test]
fn node_pty_import() {
    let result = eval_ext(r#"import pty from "node-pty";"#, r#"typeof pty.spawn"#);
    assert_eq!(result, "function");
}

#[test]
fn node_pty_named_import() {
    let result = eval_ext(r#"import { spawn } from "node-pty";"#, r#"typeof spawn"#);
    assert_eq!(result, "function");
}

#[test]
fn node_pty_spawn_rejects_unsupported_native_io() {
    let result = eval_ext(
        r#"import { spawn } from "node-pty";"#,
        r#"(() => {
            try {
                spawn('/bin/sh', []);
                return 'FAKE_PROCESS';
            } catch (err) {
                return err instanceof Error
                    && err.code === 'ERR_PI_SHIM_UNSUPPORTED_OPERATION'
                    && err.message.includes('node-pty.spawn')
                    && err.message.includes('pi.exec');
            }
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── jsdom ──────────────────────────────────────────────────────────────────

#[test]
fn jsdom_import() {
    let result = eval_ext(r#"import { JSDOM } from "jsdom";"#, r#"typeof JSDOM"#);
    assert_eq!(result, "function");
}

#[test]
fn jsdom_construct() {
    let result = eval_ext(
        r#"import { JSDOM } from "jsdom";"#,
        r#"(() => {
            const dom = new JSDOM('<p>hello</p>');
            return dom.window !== undefined && dom.window.document !== undefined;
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn jsdom_document_query_selector() {
    let result = eval_ext(
        r#"import { JSDOM } from "jsdom";"#,
        r#"(() => {
            const dom = new JSDOM('<div>test</div>');
            const els = dom.window.document.querySelectorAll('div');
            return Array.isArray(els);
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn jsdom_body_text_content() {
    let result = eval_ext(
        r#"import { JSDOM } from "jsdom";"#,
        r#"(() => {
            const dom = new JSDOM('<p>hello world</p>');
            return dom.window.document.body.textContent;
        })()"#,
    );
    assert_eq!(result, "hello world");
}

// ─── @mozilla/readability ───────────────────────────────────────────────────

#[test]
fn readability_import() {
    let result = eval_ext(
        r#"import { Readability } from "@mozilla/readability";"#,
        r#"typeof Readability"#,
    );
    assert_eq!(result, "function");
}

#[test]
fn readability_parse() {
    let result = eval_ext(
        r#"import { Readability } from "@mozilla/readability";
import { JSDOM } from "jsdom";"#,
        r#"(() => {
            const dom = new JSDOM('<article><p>Some article text</p></article>');
            const reader = new Readability(dom.window.document);
            const article = reader.parse();
            return article !== null && typeof article.title === 'string' && typeof article.content === 'string';
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── beautiful-mermaid ──────────────────────────────────────────────────────

#[test]
fn beautiful_mermaid_import() {
    let result = eval_ext(
        r#"import { renderMermaidAscii } from "beautiful-mermaid";"#,
        r#"typeof renderMermaidAscii"#,
    );
    assert_eq!(result, "function");
}

#[test]
fn beautiful_mermaid_render() {
    let result = eval_ext(
        r#"import { renderMermaidAscii } from "beautiful-mermaid";"#,
        r#"(() => {
            const out = renderMermaidAscii('graph TD\n  A-->B');
            return typeof out === 'string' && out.length > 0;
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── @aliou/pi-utils-settings ───────────────────────────────────────────────

#[test]
fn aliou_settings_import() {
    let result = eval_ext(
        r#"import { ConfigLoader, ArrayEditor, registerSettingsCommand, getNestedValue, setNestedValue } from "@aliou/pi-utils-settings";"#,
        r#"(() => {
            return [ConfigLoader, ArrayEditor, registerSettingsCommand, getNestedValue, setNestedValue]
                .every(x => typeof x !== 'undefined');
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn aliou_settings_config_loader() {
    let result = eval_ext(
        r#"import { ConfigLoader } from "@aliou/pi-utils-settings";"#,
        r#"(() => {
            const loader = new ConfigLoader({ path: '/tmp/config.json' });
            const data = loader.load();
            return typeof data === 'object';
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn aliou_settings_nested_value() {
    let result = eval_ext(
        r#"import { getNestedValue, setNestedValue } from "@aliou/pi-utils-settings";"#,
        r#"(() => {
            const obj = {};
            setNestedValue(obj, 'a.b.c', 42);
            return getNestedValue(obj, 'a.b.c');
        })()"#,
    );
    assert_eq!(result, "42");
}

// ─── @aliou/sh ──────────────────────────────────────────────────────────────

#[test]
fn aliou_sh_import() {
    let result = eval_ext(
        r#"import { parse, tokenize, quote } from "@aliou/sh";"#,
        r#"(() => {
            return typeof parse === 'function' && typeof tokenize === 'function' && typeof quote === 'function';
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn aliou_sh_parse() {
    let result = eval_ext(
        r#"import { parse } from "@aliou/sh";"#,
        r#"(() => {
            const result = parse('echo hello');
            return !!(
                result &&
                result.ast &&
                Array.isArray(result.ast.body) &&
                result.ast.body.length === 1 &&
                result.ast.body[0] &&
                result.ast.body[0].command &&
                result.ast.body[0].command.type === 'SimpleCommand'
            );
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── @marckrenn/pi-sub-shared ───────────────────────────────────────────────

#[test]
fn marckrenn_shared_import() {
    let result = eval_ext(
        r#"import { PROVIDERS, getDefaultCoreSettings } from "@marckrenn/pi-sub-shared";"#,
        r#"(() => {
            return Array.isArray(PROVIDERS) && typeof getDefaultCoreSettings === 'function';
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn marckrenn_shared_providers() {
    let result = eval_ext(
        r#"import { PROVIDERS } from "@marckrenn/pi-sub-shared";"#,
        r#"PROVIDERS.length > 0"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn marckrenn_shared_default_settings() {
    let result = eval_ext(
        r#"import { getDefaultCoreSettings } from "@marckrenn/pi-sub-shared";"#,
        r#"(() => {
            const settings = getDefaultCoreSettings();
            return typeof settings === 'object' && settings !== null;
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn marckrenn_shared_model_multipliers() {
    let result = eval_ext(
        r#"import { MODEL_MULTIPLIERS } from "@marckrenn/pi-sub-shared";"#,
        r#"typeof MODEL_MULTIPLIERS === 'object'"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn marckrenn_shared_provider_metadata_detection_fields() {
    let result = eval_ext(
        r#"import { PROVIDERS, PROVIDER_METADATA } from "@marckrenn/pi-sub-shared";"#,
        r#"(() => {
            return PROVIDERS.every((provider) => {
                const detection = PROVIDER_METADATA[provider] && PROVIDER_METADATA[provider].detection;
                return detection &&
                    Array.isArray(detection.providerTokens) &&
                    Array.isArray(detection.modelTokens);
            });
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── turndown ───────────────────────────────────────────────────────────────

#[test]
fn turndown_import() {
    let result = eval_ext(
        r#"import TurndownService from "turndown";"#,
        r#"typeof TurndownService"#,
    );
    assert_eq!(result, "function");
}

#[test]
fn turndown_convert_html() {
    let result = eval_ext(
        r#"import TurndownService from "turndown";"#,
        r#"(() => {
            const td = new TurndownService();
            const md = td.turndown('<p>hello <b>world</b></p>');
            return typeof md === 'string' && md.length > 0;
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── @xterm/headless ────────────────────────────────────────────────────────

#[test]
fn xterm_headless_import() {
    let result = eval_ext(
        r#"import { Terminal } from "@xterm/headless";"#,
        r#"typeof Terminal"#,
    );
    assert_eq!(result, "function");
}

#[test]
fn xterm_headless_construct() {
    let result = eval_ext(
        r#"import { Terminal } from "@xterm/headless";"#,
        r#"(() => {
            const term = new Terminal({ cols: 120, rows: 40 });
            return term.cols === 120 && term.rows === 40;
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── @opentelemetry/api ─────────────────────────────────────────────────────

#[test]
fn opentelemetry_import() {
    let result = eval_ext(
        r#"import { trace, context, SpanStatusCode } from "@opentelemetry/api";"#,
        r#"(() => {
            return typeof trace.getTracer === 'function'
                && typeof context.active === 'function'
                && SpanStatusCode.OK === 1;
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn opentelemetry_tracer() {
    let result = eval_ext(
        r#"import { trace } from "@opentelemetry/api";"#,
        r#"(() => {
            const tracer = trace.getTracer('test');
            const span = tracer.startSpan('op');
            span.setAttribute('key', 'value');
            span.setStatus({ code: 1 });
            span.end();
            return true;
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── @juanibiapina/pi-extension-settings ────────────────────────────────────

#[test]
fn juanibiapina_settings_import() {
    let result = eval_ext(
        r#"import { getSetting } from "@juanibiapina/pi-extension-settings";"#,
        r#"typeof getSetting"#,
    );
    assert_eq!(result, "function");
}

#[test]
fn juanibiapina_settings_default() {
    let result = eval_ext(
        r#"import { getSetting } from "@juanibiapina/pi-extension-settings";"#,
        r#"(() => {
            const val = getSetting(null, 'theme', 'dark');
            return val;
        })()"#,
    );
    assert_eq!(result, "dark");
}

// ─── @xterm/addon-serialize ─────────────────────────────────────────────────

#[test]
fn xterm_addon_serialize_import() {
    let result = eval_ext(
        r#"import { SerializeAddon } from "@xterm/addon-serialize";"#,
        r#"typeof SerializeAddon"#,
    );
    assert_eq!(result, "function");
}

// ─── turndown-plugin-gfm ───────────────────────────────────────────────────

#[test]
fn turndown_plugin_gfm_import() {
    let result = eval_ext(
        r#"import { gfm, tables } from "turndown-plugin-gfm";"#,
        r#"typeof gfm === 'function' && typeof tables === 'function'"#,
    );
    assert_eq!(result, "true");
}

// ─── @opentelemetry/resources ───────────────────────────────────────────────

#[test]
fn otel_resources_import() {
    let result = eval_ext(
        r#"import { Resource, resourceFromAttributes } from "@opentelemetry/resources";"#,
        r#"typeof resourceFromAttributes === 'function'"#,
    );
    assert_eq!(result, "true");
}

// ─── @opentelemetry/sdk-trace-base ──────────────────────────────────────────

#[test]
fn otel_sdk_trace_import() {
    let result = eval_ext(
        r#"import { BasicTracerProvider, BatchSpanProcessor } from "@opentelemetry/sdk-trace-base";"#,
        r#"typeof BasicTracerProvider === 'function' && typeof BatchSpanProcessor === 'function'"#,
    );
    assert_eq!(result, "true");
}

// ─── @opentelemetry/semantic-conventions ─────────────────────────────────────

#[test]
fn otel_semantic_conventions_import() {
    let result = eval_ext(
        r#"import { SemanticResourceAttributes } from "@opentelemetry/semantic-conventions";"#,
        r#"SemanticResourceAttributes.SERVICE_NAME === 'service.name'"#,
    );
    assert_eq!(result, "true");
}

// ─── node:util stripVTControlCharacters ─────────────────────────────────────

#[test]
fn node_util_strip_vt_control_chars() {
    let result = eval_ext(
        r#"import { stripVTControlCharacters } from "node:util";"#,
        r#"typeof stripVTControlCharacters"#,
    );
    assert_eq!(result, "function");
}

// ─── openai ────────────────────────────────────────────────────────────────

#[test]
fn openai_imports() {
    let result = eval_ext(
        r#"import OpenAI, { OpenAI as NamedOpenAI } from "openai";"#,
        r#"(() => {
            const client = new OpenAI({ apiKey: "test" });
            return typeof client.chat.completions.create === 'function'
                && typeof NamedOpenAI === 'function';
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── adm-zip ───────────────────────────────────────────────────────────────

#[test]
fn adm_zip_import() {
    let result = eval_ext(
        r#"import AdmZip from "adm-zip";"#,
        r#"(() => {
            const zip = new AdmZip();
            return Array.isArray(zip.getEntries())
                && typeof zip.readAsText === 'function'
                && typeof zip.extractAllTo === 'function';
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── linkedom ──────────────────────────────────────────────────────────────

#[test]
fn linkedom_parse_html() {
    let result = eval_ext(
        r#"import { parseHTML } from "linkedom";"#,
        r#"(() => {
            const { document } = parseHTML('<div>ok</div>');
            return document.documentElement.outerHTML === '<div>ok</div>'
                && typeof document.querySelector === 'function'
                && Array.isArray(document.querySelectorAll('div'));
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── @sourcegraph/scip-typescript ──────────────────────────────────────────

#[test]
fn scip_typescript_import() {
    let result = eval_ext(
        r#"import { scip } from "@sourcegraph/scip-typescript";"#,
        r#"(() => {
            const idx = new scip.Index();
            return typeof scip.Index === 'function' && typeof idx === 'object';
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn scip_typescript_subpath_import() {
    let result = eval_ext(
        r#"import { scip } from "@sourcegraph/scip-typescript/dist/src/scip.js";"#,
        r#"(() => {
            const idx = new scip.Index();
            return typeof scip.Index === 'function' && typeof idx === 'object';
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn scip_typescript_main_import() {
    let result = eval_ext(
        r#"import main from "@sourcegraph/scip-typescript/dist/src/main.js";"#,
        r#"typeof main"#,
    );
    assert_eq!(result, "function");
}

// ─── ws ────────────────────────────────────────────────────────────────────

#[test]
fn ws_imports() {
    let result = eval_ext(
        r#"import WebSocket, { WebSocketServer } from "ws";"#,
        r#"(() => {
            const ws = new WebSocket("ws://example");
            const server = new WebSocketServer();
            let sendCode = "";
            try { ws.send("payload"); } catch (err) { sendCode = err.code || ""; }
            return typeof ws.send === 'function'
                && ws.readyState === WebSocket.CONNECTING
                && sendCode === 'ERR_PI_SHIM_UNSUPPORTED_OPERATION'
                && typeof server.on === 'function'
                && typeof WebSocket.Server === 'function';
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn zod_enforces_runtime_schema_validation_and_rejects_bad_types() {
    let result = eval_ext(
        r#"import { z, ZodError } from "zod";"#,
        r#"(() => {
            const Schema = z.object({
                name: z.string().min(2),
                count: z.number().int().nonnegative().default(1),
                mode: z.enum(["fast", "safe"]),
            }).strict();
            const ok = Schema.parse({ name: "pi", mode: "safe" });
            const badType = Schema.safeParse({ name: 42, mode: "safe" });
            const badStrict = Schema.safeParse({ name: "pi", mode: "safe", extra: true });
            return ok.count === 1
                && badType.success === false
                && (badType.error instanceof ZodError)
                && badStrict.success === false;
        })()"#,
    );
    assert_eq!(result, "true");
}

#[test]
fn node_pty_default_and_named_spawns_cannot_return_fake_processes() {
    let result = eval_ext(
        r#"import pty, { spawn } from "node-pty";"#,
        r#"(() => {
            const codes = [];
            for (const fn of [
                () => spawn('/bin/sh', []),
                () => pty.spawn('powershell.exe', [], { cols: 120, rows: 40 }),
                () => spawn('/bin/sh', ['-c', 'echo secret'], { env: { TOKEN: 'secret' } }),
            ]) {
                try {
                    fn();
                    codes.push('FAKE_PROCESS');
                } catch (err) {
                    codes.push(err.message.includes('secret') ? 'LEAKED_ARGUMENTS' : err.code);
                }
            }
            return codes.join(',');
        })()"#,
    );
    assert_eq!(
        result,
        "ERR_PI_SHIM_UNSUPPORTED_OPERATION,ERR_PI_SHIM_UNSUPPORTED_OPERATION,ERR_PI_SHIM_UNSUPPORTED_OPERATION"
    );
}

#[test]
fn chokidar_default_and_named_watchers_close_without_queued_callbacks() {
    let result = eval_ext(
        r#"import chokidar, { watch } from "chokidar";"#,
        r#"(() => {
            let callbacks = 0;
            const results = [];
            for (const create of [
                () => watch([]),
                () => chokidar.watch(".", { persistent: false, ignoreInitial: true }),
                () => watch([".", "./nested"], { usePolling: true }),
            ]) {
                const watcher = create()
                    .on("ready", () => callbacks++)
                    .on("all", () => callbacks++);
                const opened = !watcher.closed && typeof watcher.getWatched === "function";
                watcher.close();
                results.push(opened && watcher.closed && Object.keys(watcher.getWatched()).length === 0);
            }
            return chokidar.watch === watch && results.every(Boolean) && callbacks === 0;
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── axios ─────────────────────────────────────────────────────────────────

#[test]
fn axios_imports() {
    let result = eval_ext(
        r#"import axios from "axios";"#,
        r#"(() => {
            const req = axios.get("https://example.com");
            return typeof axios.create === 'function' && typeof req.then === 'function';
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── open ──────────────────────────────────────────────────────────────────

#[test]
fn open_imports() {
    let result = eval_ext(
        r#"import open from "open";"#,
        r#"(() => {
            const p = open("https://example.com");
            return typeof p.then === 'function';
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── commander ─────────────────────────────────────────────────────────────

#[test]
fn commander_imports() {
    let result = eval_ext(
        r#"import { Command, program } from "commander";"#,
        r#"(() => {
            const cmd = new Command("test").option("-f, --flag").action(() => {});
            return typeof cmd.parse === 'function' && typeof program.parse === 'function';
        })()"#,
    );
    assert_eq!(result, "true");
}

// ─── chalk ─────────────────────────────────────────────────────────────────

#[test]
fn chalk_imports() {
    let result = eval_ext(
        r#"import chalk from "chalk";"#,
        r#"(() => {
            return chalk.red.bold("hi") === "hi" && typeof chalk.hex("fff") === 'function';
        })()"#,
    );
    assert_eq!(result, "true");
}
