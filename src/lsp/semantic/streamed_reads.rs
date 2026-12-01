//! Tool-to-wire coverage for streamed symbol and source-navigation reads.

use std::process::{Command, Stdio};

use asupersync::runtime::{Runtime, RuntimeBuilder};
use serde_json::{Value, json};

use super::LspTool;
use crate::config::Config;
use crate::error::Result;
use crate::lsp::client::try_path_to_uri;
use crate::tools::{Tool, ToolOutput};

const SERVER: &str = include_str!("streamed_reads/server.py");

const ANALYSES: [(&str, &str, &str); 8] = [
    (
        "diagnostics",
        "textDocument/diagnostic",
        "/diagnostics/0/message",
    ),
    (
        "workspace_diagnostics",
        "textDocument/diagnostic",
        "/entries/0/diagnostics/0/message",
    ),
    (
        "project_diagnostics",
        "workspace/diagnostic",
        "/reports/0/items/0/message",
    ),
    (
        "code_actions",
        "textDocument/codeAction",
        "/actions/0/title",
    ),
    (
        "incoming_calls",
        "textDocument/prepareCallHierarchy",
        "/items/0/name",
    ),
    (
        "outgoing_calls",
        "textDocument/prepareCallHierarchy",
        "/items/0/name",
    ),
    (
        "supertypes",
        "textDocument/prepareTypeHierarchy",
        "/items/0/name",
    ),
    (
        "subtypes",
        "textDocument/prepareTypeHierarchy",
        "/items/0/name",
    ),
];

fn analysis_input(action: &str) -> Value {
    let mut input = json!({"action":action,"file":"anchor.pistream","timeout":5});
    if matches!(
        action,
        "incoming_calls" | "outgoing_calls" | "supertypes" | "subtypes"
    ) {
        input["symbol"] = json!("anchor");
    }
    input
}

fn payload(output: ToolOutput) -> Value {
    assert!(!output.is_error);
    let mut details = output.details.expect("structured tool result");
    // Workspace symbols retain the existing nested details envelope.
    if let Some(payload) = details.get_mut("payload") {
        return payload.take();
    }
    details
}

struct Peer {
    // Drop the tool and its child process before removing the fixture root.
    tool: LspTool,
    runtime: Runtime,
    root: tempfile::TempDir,
}

impl Peer {
    fn new(mode: &str) -> Option<Self> {
        let python = ["python3", "python"].into_iter().find(|program| {
            Command::new(program)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        });
        let Some(python) = python else {
            eprintln!("SKIP streamed semantic stdio tests: Python is unavailable");
            return None;
        };
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("anchor.pistream"), "fn anchor() {}\n").unwrap();
        let config: Config = serde_json::from_value(json!({"lsp": {
            "enabled":true, "servers":{"streamed-semantic-fixture": {
                "command":python,
                "args":["-u","-c",SERVER,mode,root.path().display().to_string()],
                "languages":["plaintext"], "extensions":[".pistream"], "rootMarkers":[]
            }}
        }}))
        .unwrap();
        let tool = LspTool::new(root.path(), Some(&config));
        let runtime = RuntimeBuilder::current_thread().build().unwrap();
        Some(Self {
            tool,
            runtime,
            root,
        })
    }

    fn run(&self, action: &str, extra: &Value) -> Result<ToolOutput> {
        let mut input = json!({"action":action,"file":"anchor.pistream","timeout":5});
        if action == "symbols" {
            input["query"] = json!("a");
        } else {
            input["position"] = json!({"line":0,"character":3});
        }
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.runtime
            .block_on(self.tool.execute("streamed-read-test", input, None))
    }

    fn analyze(&self, action: &str, extra: &Value) -> Result<ToolOutput> {
        let mut input = analysis_input(action);
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.runtime
            .block_on(self.tool.execute("analysis-freshness-test", input, None))
    }

    fn frames(&self, method: &str) -> Vec<Value> {
        std::fs::read_to_string(self.root.path().join("streamed-read-frames.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|frame| frame["method"] == method)
            .collect()
    }

    fn assert_reusable(&self) {
        let output = self.run("hover", &json!({})).unwrap();
        assert!(!output.is_error);
        assert_eq!(payload(output)["hover"], "still usable");
        assert!(!self.root.path().join("metadata-target.rs").exists());
        assert!(self.frames("workspace/executeCommand").is_empty());
    }
}

#[test]
fn workspace_symbols_merge_streams_before_lazy_resolution() {
    for mode in ["stream", "terminal-empty", "legacy"] {
        let Some(peer) = Peer::new(mode) else {
            return;
        };
        let output = peer.run("symbols", &json!({"resolve":true})).unwrap();
        assert!(!output.is_error);
        let details = payload(output);
        assert_eq!(details["count"], 2);
        assert_eq!(details["total"], 2);
        assert_eq!(details["responseComplete"], true);
        assert_eq!(details["truncated"], false);
        assert_eq!(details["resolvedCount"], 1);
        assert_eq!(details["symbols"][1]["name"], "界");
        assert_eq!(
            details["symbols"][1]["location"]["uri"],
            "untitled:virtual-target"
        );
        let resolves = peer.frames("workspaceSymbol/resolve");
        assert_eq!(resolves.len(), 1);
        assert_eq!(
            resolves[0]["params"]["data"],
            json!({"ticket":7,"nested":[true,null,"$(not executed)"]})
        );
        assert!(resolves[0]["params"]["location"].get("range").is_none());
        assert_eq!(peer.frames("workspace/symbol").len(), 1);
        peer.assert_reusable();
    }
}

#[test]
fn every_array_navigation_action_uses_streams_and_preserves_location_links() {
    for (action, method) in [
        ("references", "textDocument/references"),
        ("definition", "textDocument/definition"),
        ("type_definition", "textDocument/typeDefinition"),
        ("implementation", "textDocument/implementation"),
    ] {
        for mode in ["stream", "terminal-empty", "legacy"] {
            let Some(peer) = Peer::new(mode) else {
                return;
            };
            let details = payload(peer.run(action, &json!({})).unwrap());
            assert_eq!(details["total"], 2);
            assert_eq!(details["count"], 2);
            assert_eq!(details["responseComplete"], true);
            assert_eq!(details["locations"][1]["uri"], "untitled:virtual-target");
            let frames = peer.frames(method);
            assert_eq!(
                frames.len(),
                1,
                "a populated stream must not trigger warmup replay"
            );
            assert!(frames[0]["params"]["partialResultToken"].is_string());
            if action == "references" {
                assert_eq!(frames[0]["params"]["context"]["includeDeclaration"], true);
            } else {
                assert!(details["locations"][0]["targetSelectionRange"].is_object());
                assert!(details["locations"][0]["originSelectionRange"].is_object());
            }
            peer.assert_reusable();
        }
    }
}

#[test]
fn nonstreamed_single_locations_and_null_results_remain_supported() {
    for action in ["definition", "type_definition", "implementation"] {
        let Some(peer) = Peer::new("single") else {
            return;
        };
        let details = payload(peer.run(action, &json!({})).unwrap());
        assert_eq!(details["total"], 1);
        assert_eq!(details["count"], 1);
        peer.assert_reusable();
    }
    for action in ["symbols", "references"] {
        let Some(peer) = Peer::new("legacy-null") else {
            return;
        };
        let details = payload(peer.run(action, &json!({})).unwrap());
        assert_eq!(details["total"], 0);
        assert_eq!(details["count"], 0);
        peer.assert_reusable();
    }
}

#[test]
fn display_limits_do_not_limit_validation_or_hide_stream_totals() {
    for action in ["symbols", "references"] {
        let Some(peer) = Peer::new("stream") else {
            return;
        };
        let details = payload(peer.run(action, &json!({"limit":1})).unwrap());
        assert_eq!(details["total"], 2);
        assert_eq!(details["count"], 1);
        assert_eq!(details["truncated"], true);
        let Some(peer) = Peer::new("bad-tail") else {
            return;
        };
        assert!(peer.run(action, &json!({"limit":1})).is_err());
        assert!(peer.frames("workspaceSymbol/resolve").is_empty());
        peer.assert_reusable();
    }
}

#[test]
fn failed_ambiguous_and_oversized_streams_cannot_become_partial_success() {
    for action in ["symbols", "references"] {
        for (mode, marker) in [
            ("malformed-fragment", "LSP_PARTIAL_RESULT"),
            ("nonempty-terminal", "LSP_PARTIAL_RESULT"),
            ("too-many", "combined item limit"),
            ("oversized", "LSP_PARTIAL_RESULT"),
            ("error", "search failed after progress"),
        ] {
            let Some(peer) = Peer::new(mode) else {
                return;
            };
            let error = peer.run(action, &json!({"limit":1})).unwrap_err();
            assert!(error.to_string().contains(marker), "{mode}: {error}");
            assert!(peer.frames("workspaceSymbol/resolve").is_empty());
            peer.assert_reusable();
        }
    }
}

#[test]
fn empty_navigation_streams_keep_the_existing_warmup_retry_policy() {
    let Some(peer) = Peer::new("warmup") else {
        return;
    };
    let details = payload(peer.run("references", &json!({})).unwrap());
    assert_eq!(details["total"], 2);
    let frames = peer.frames("textDocument/references");
    assert_eq!(frames.len(), 2);
    assert_ne!(
        frames[0]["params"]["partialResultToken"],
        frames[1]["params"]["partialResultToken"]
    );

    // Workspace symbols did not participate in empty-result warmup retries.
    let Some(peer) = Peer::new("warmup") else {
        return;
    };
    let details = payload(peer.run("symbols", &json!({})).unwrap());
    assert_eq!(details["total"], 0);
    assert_eq!(peer.frames("workspace/symbol").len(), 1);
}

#[test]
fn server_retry_discards_old_fragments_and_uses_a_fresh_token() {
    let Some(peer) = Peer::new("retry") else {
        return;
    };
    let details = payload(peer.run("references", &json!({})).unwrap());
    assert_eq!(details["total"], 2);
    let text = details.to_string();
    assert!(!text.contains("discarded-attempt"));
    assert!(!text.contains("late-old-attempt"));
    let frames = peer.frames("textDocument/references");
    assert_eq!(frames.len(), 2);
    assert_ne!(
        frames[0]["params"]["partialResultToken"],
        frames[1]["params"]["partialResultToken"]
    );
    peer.assert_reusable();
}

#[test]
fn progress_without_completion_times_out_and_releases_the_client_lane() {
    let Some(peer) = Peer::new("stall") else {
        return;
    };
    let error = peer.run("references", &json!({"timeout":1})).unwrap_err();
    assert!(error.to_string().contains("LSP_TIMEOUT"), "{error}");
    peer.assert_reusable();
    let requests = peer.frames("textDocument/references");
    let cancellations = peer.frames("$/cancelRequest");
    assert_eq!(requests.len(), 1);
    assert_eq!(cancellations.len(), 1);
    assert_eq!(cancellations[0]["params"]["id"], requests[0]["id"]);
}

#[test]
fn streamed_results_do_not_bypass_the_source_drift_fence() {
    for action in ["symbols", "references"] {
        let Some(peer) = Peer::new("source-change") else {
            return;
        };
        let error = peer.run(action, &json!({})).unwrap_err();
        assert!(error.to_string().contains("LSP_SEMANTIC_STALE"), "{error}");
        assert!(peer.frames("workspaceSymbol/resolve").is_empty());
        peer.assert_reusable();
    }
}

#[test]
fn semantic_reads_and_completions_refresh_changed_peer_documents() {
    for (action, field, location) in [
        ("hover", "/hover", false),
        ("completion", "/items/0/label", false),
        ("definition", "/locations/0/uri", true),
        ("references", "/locations/0/uri", true),
        ("type_definition", "/locations/0/uri", true),
        ("implementation", "/locations/0/uri", true),
        ("symbols", "/symbols/0/name", false),
    ] {
        let Some(peer) = Peer::new("peer-sync") else {
            return;
        };
        let dependency = peer.root.path().join("dependency.pistream");
        std::fs::write(&dependency, "old_name\n").unwrap();
        peer.run("hover", &json!({"file":"dependency.pistream"}))
            .unwrap();
        let before = payload(peer.run(action, &json!({})).unwrap());
        assert_eq!(
            before.pointer(field).and_then(Value::as_str),
            Some(if location {
                "untitled:old_name"
            } else {
                "old_name"
            }),
            "{action}"
        );

        // An ordinary edit/write/bash changes the disk, not the server's
        // retained overlay. Query a DIFFERENT file without reopening the peer.
        // Equal-length contents prevent file-size heuristics from passing.
        std::fs::write(&dependency, "new_name\n").unwrap();
        for _ in 0..2 {
            let after = payload(peer.run(action, &json!({})).unwrap());
            assert_eq!(
                after.pointer(field).and_then(Value::as_str),
                Some(if location {
                    "untitled:new_name"
                } else {
                    "new_name"
                }),
                "{action}"
            );
        }
        let changes = peer.frames("textDocument/didChange");
        assert_eq!(changes.len(), 1, "{action}: unchanged peers are not resent");
        assert_eq!(
            changes[0]["params"]["textDocument"]["uri"],
            try_path_to_uri(&dependency.canonicalize().unwrap()).unwrap()
        );
        assert_eq!(
            changes[0]["params"]["contentChanges"],
            json!([{"text":"new_name\n"}])
        );
        assert_eq!(peer.frames("textDocument/didOpen").len(), 2);
        assert!(peer.frames("textDocument/didClose").is_empty());
        assert!(peer.frames("workspace/executeCommand").is_empty());
        assert_eq!(
            std::fs::read_to_string(peer.root.path().join("anchor.pistream")).unwrap(),
            "fn anchor() {}\n"
        );
    }
}

#[test]
fn an_unreadable_retained_peer_cannot_silently_produce_stale_semantic_results() {
    for (action, method, field) in [
        ("hover", "textDocument/hover", "/hover"),
        ("completion", "textDocument/completion", "/items/0/label"),
    ] {
        let Some(peer) = Peer::new("peer-sync") else {
            return;
        };
        let dependency = peer.root.path().join("dependency.pistream");
        std::fs::write(&dependency, "old_name\n").unwrap();
        peer.run("hover", &json!({"file":"dependency.pistream"}))
            .unwrap();
        peer.run(action, &json!({})).unwrap();
        let requests = peer.frames(method).len();

        // The file is still regular, but no longer valid LSP source text.
        // Swallowing refresh errors would ask the server using its old copy.
        std::fs::write(&dependency, [0xff_u8]).unwrap();
        assert!(peer.run(action, &json!({})).is_err(), "{action}");
        assert_eq!(peer.frames(method).len(), requests);
        assert!(peer.frames("textDocument/didChange").is_empty());

        std::fs::write(&dependency, "new_name\n").unwrap();
        let recovered = payload(peer.run(action, &json!({})).unwrap());
        assert_eq!(
            recovered.pointer(field).and_then(Value::as_str),
            Some("new_name")
        );
        assert_eq!(peer.frames(method).len(), requests + 1);
        assert_eq!(peer.frames("textDocument/didChange").len(), 1);
    }
}

#[test]
fn semantic_reads_retire_moved_peer_overlays_without_reopening_them() {
    for (action, field) in [("hover", "/hover"), ("completion", "/items/0/label")] {
        let Some(peer) = Peer::new("peer-sync") else {
            return;
        };
        let dependency = peer.root.path().join("dependency.pistream");
        std::fs::write(&dependency, "old_name\n").unwrap();
        peer.run("hover", &json!({"file":"dependency.pistream"}))
            .unwrap();
        peer.run(action, &json!({})).unwrap();
        let uri = try_path_to_uri(&dependency.canonicalize().unwrap()).unwrap();
        std::fs::rename(&dependency, peer.root.path().join("moved.pistream")).unwrap();

        let result = payload(peer.run(action, &json!({})).unwrap());
        assert_eq!(
            result.pointer(field).and_then(Value::as_str),
            Some("not-open")
        );
        let closes = peer.frames("textDocument/didClose");
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0]["params"]["textDocument"]["uri"], uri);
        assert_eq!(peer.frames("textDocument/didOpen").len(), 2);
        assert!(peer.frames("textDocument/didChange").is_empty());
    }
}

#[test]
fn cancelled_semantic_reads_do_not_refresh_peers_or_send_requests() {
    for (action, method, field) in [
        ("hover", "textDocument/hover", "/hover"),
        ("completion", "textDocument/completion", "/items/0/label"),
    ] {
        let Some(peer) = Peer::new("peer-sync") else {
            return;
        };
        let dependency = peer.root.path().join("dependency.pistream");
        std::fs::write(&dependency, "old_name\n").unwrap();
        peer.run("hover", &json!({"file":"dependency.pistream"}))
            .unwrap();
        peer.run(action, &json!({})).unwrap();
        let requests = peer.frames(method).len();
        std::fs::write(&dependency, "new_name\n").unwrap();

        let owner = crate::agent_cx::AgentCx::for_request();
        owner.cancel_with(
            asupersync::types::CancelKind::User,
            Some("cancel semantic inspection"),
        );
        let error = peer
            .runtime
            .block_on(owner.with_current(peer.tool.execute(
                "cancelled-semantic-read",
                json!({
                    "action":action,"file":"anchor.pistream",
                    "position":{"line":0,"character":3},"timeout":5
                }),
                None,
            )))
            .unwrap_err();
        assert!(error.to_string().contains("LSP_CANCELLED"), "{error}");
        assert_eq!(peer.frames(method).len(), requests);
        assert!(peer.frames("textDocument/didChange").is_empty());

        // Cancellation does not lose the pending refresh or poison the lane.
        let recovered = payload(peer.run(action, &json!({})).unwrap());
        assert_eq!(
            recovered.pointer(field).and_then(Value::as_str),
            Some("new_name")
        );
        assert_eq!(peer.frames("textDocument/didChange").len(), 1);
    }
}

#[test]
fn fresh_diagnostics_actions_and_hierarchies_observe_changed_peer_overlays() {
    for (action, method, field) in ANALYSES {
        let Some(peer) = Peer::new("analysis-pull") else {
            return;
        };
        let dependency = peer.root.path().join("dependency.pistream");
        std::fs::write(&dependency, "old_name\n").unwrap();
        peer.run("hover", &json!({"file":"dependency.pistream"}))
            .unwrap();
        let before = payload(peer.analyze(action, &json!({})).unwrap());
        assert_eq!(
            before.pointer(field).and_then(Value::as_str),
            Some("old_name"),
            "{action}"
        );

        std::fs::write(&dependency, "new_name\n").unwrap();
        for _ in 0..2 {
            let after = payload(peer.analyze(action, &json!({})).unwrap());
            assert_eq!(
                after.pointer(field).and_then(Value::as_str),
                Some("new_name"),
                "{action}"
            );
        }
        let changes = peer.frames("textDocument/didChange");
        assert_eq!(
            changes.len(),
            1,
            "{action}: unchanged sources are not resent"
        );
        assert_eq!(
            changes[0]["params"]["textDocument"]["uri"],
            try_path_to_uri(&dependency.canonicalize().unwrap()).unwrap()
        );
        assert_eq!(
            changes[0]["params"]["contentChanges"],
            json!([{"text":"new_name\n"}])
        );
        assert_eq!(peer.frames(method).len(), 3, "{action}");
        assert_eq!(
            peer.frames("textDocument/didOpen").len(),
            if action == "project_diagnostics" {
                1
            } else {
                2
            },
            "native project diagnostics must not open its anchor or reported resources"
        );
        assert!(peer.frames("textDocument/didClose").is_empty());
        assert!(peer.frames("workspace/executeCommand").is_empty());
        assert_eq!(
            std::fs::read_to_string(peer.root.path().join("anchor.pistream")).unwrap(),
            "fn anchor() {}\n"
        );
        if matches!(
            action,
            "diagnostics" | "workspace_diagnostics" | "code_actions"
        ) {
            let pulls = peer.frames("textDocument/diagnostic");
            assert_eq!(pulls.len(), 3);
            assert!(pulls[0]["params"].get("previousResultId").is_none());
            assert_eq!(pulls[1]["params"]["previousResultId"], "peer:old_name");
            assert_eq!(pulls[2]["params"]["previousResultId"], "peer:new_name");
        }
    }
}

#[test]
fn push_analysis_revises_the_anchor_once_and_rejects_delayed_old_context() {
    for (action, field) in [
        ("diagnostics", "/diagnostics/0/message"),
        ("workspace_diagnostics", "/entries/0/diagnostics/0/message"),
        ("code_actions", "/actions/0/title"),
    ] {
        let Some(peer) = Peer::new("analysis-push") else {
            return;
        };
        let dependency = peer.root.path().join("dependency.pistream");
        std::fs::write(&dependency, "old_name\n").unwrap();
        peer.run("hover", &json!({"file":"dependency.pistream"}))
            .unwrap();
        let before = payload(peer.analyze(action, &json!({})).unwrap());
        assert_eq!(
            before.pointer(field).and_then(Value::as_str),
            Some("old_name")
        );

        std::fs::write(&dependency, "new_name\n").unwrap();
        for _ in 0..2 {
            let after = payload(peer.analyze(action, &json!({})).unwrap());
            assert_eq!(
                after.pointer(field).and_then(Value::as_str),
                Some("new_name"),
                "{action}"
            );
        }
        // The peer sent the old anchor report both during dependency refresh
        // and after its fresh push. Neither may win the visible cache.
        let checked = payload(peer.analyze("diagnostics", &json!({})).unwrap());
        assert_eq!(checked["diagnostics"][0]["message"], "new_name");
        let changes = peer.frames("textDocument/didChange");
        assert_eq!(
            changes.len(),
            2,
            "{action}: only the changed peer and one anchor revision"
        );
        assert_eq!(
            changes[0]["params"]["contentChanges"],
            json!([{"text":"new_name\n"}])
        );
        assert_eq!(
            changes[1]["params"]["contentChanges"],
            json!([{"text":"fn anchor() {}\n"}])
        );
        assert!(peer.frames("textDocument/diagnostic").is_empty());
        assert_eq!(peer.frames("textDocument/didOpen").len(), 2);
        assert!(peer.frames("workspace/executeCommand").is_empty());
    }
}

#[test]
fn unreadable_peers_block_fresh_analysis_before_querying_and_can_recover() {
    for (action, method, field) in ANALYSES {
        let Some(peer) = Peer::new("analysis-pull") else {
            return;
        };
        let dependency = peer.root.path().join("dependency.pistream");
        std::fs::write(&dependency, "old_name\n").unwrap();
        peer.run("hover", &json!({"file":"dependency.pistream"}))
            .unwrap();
        peer.analyze(action, &json!({})).unwrap();
        let requests = peer.frames(method).len();
        std::fs::write(&dependency, [0xff_u8]).unwrap();
        match peer.analyze(action, &json!({})) {
            Err(_) => assert_ne!(action, "workspace_diagnostics"),
            Ok(output) => {
                assert_eq!(action, "workspace_diagnostics");
                assert!(output.is_error);
                let details = output.details.expect("structured diagnostic failure");
                assert_eq!(details["entries"][0]["status"], "error");
                assert_eq!(details["complete"], false);
            }
        }
        assert_eq!(peer.frames(method).len(), requests, "{action}");
        assert!(peer.frames("textDocument/didChange").is_empty());

        std::fs::write(&dependency, "new_name\n").unwrap();
        let result = payload(peer.analyze(action, &json!({})).unwrap());
        assert_eq!(
            result.pointer(field).and_then(Value::as_str),
            Some("new_name"),
            "{action}"
        );
        assert_eq!(peer.frames(method).len(), requests + 1);
        assert_eq!(peer.frames("textDocument/didChange").len(), 1);
    }
}

#[test]
fn cancelled_fresh_analysis_does_not_refresh_peers_or_send_a_query() {
    for (action, method, field) in ANALYSES {
        let Some(peer) = Peer::new("analysis-pull") else {
            return;
        };
        let dependency = peer.root.path().join("dependency.pistream");
        std::fs::write(&dependency, "old_name\n").unwrap();
        peer.run("hover", &json!({"file":"dependency.pistream"}))
            .unwrap();
        peer.analyze(action, &json!({})).unwrap();
        let requests = peer.frames(method).len();
        std::fs::write(&dependency, "new_name\n").unwrap();
        let owner = crate::agent_cx::AgentCx::for_request();
        owner.cancel_with(
            asupersync::types::CancelKind::User,
            Some("cancel fresh analysis"),
        );
        let error = peer
            .runtime
            .block_on(owner.with_current(peer.tool.execute(
                "cancelled-analysis",
                analysis_input(action),
                None,
            )))
            .unwrap_err();
        assert!(error.to_string().contains("LSP_CANCELLED"), "{error}");
        assert_eq!(peer.frames(method).len(), requests, "{action}");
        assert!(peer.frames("textDocument/didChange").is_empty());

        let result = payload(peer.analyze(action, &json!({})).unwrap());
        assert_eq!(
            result.pointer(field).and_then(Value::as_str),
            Some("new_name"),
            "{action}"
        );
        assert_eq!(peer.frames("textDocument/didChange").len(), 1);
    }
}

#[test]
fn retained_action_and_hierarchy_handles_do_not_refresh_away_source_drift() {
    for (action, selector, field, method, marker) in [
        (
            "code_actions",
            "actionId",
            "/actions/0/actionId",
            "textDocument/codeAction",
            "LSP_EDIT_CONFLICT",
        ),
        (
            "outgoing_calls",
            "hierarchyId",
            "/items/0/hierarchyId",
            "textDocument/prepareCallHierarchy",
            "LSP_HIERARCHY_EXPIRED",
        ),
    ] {
        let Some(peer) = Peer::new("analysis-pull") else {
            return;
        };
        let dependency = peer.root.path().join("dependency.pistream");
        std::fs::write(&dependency, "old_name\n").unwrap();
        peer.run("hover", &json!({"file":"dependency.pistream"}))
            .unwrap();
        let listing = payload(peer.analyze(action, &json!({})).unwrap());
        let id = listing.pointer(field).unwrap().clone();
        let requests = peer.frames(method).len();
        let traversals = peer.frames("callHierarchy/outgoingCalls").len();
        std::fs::write(&dependency, "new_name\n").unwrap();
        let changed = "fn modified() {}\n";
        let anchor = peer.root.path().join("anchor.pistream");
        std::fs::write(&anchor, changed).unwrap();
        let mut selection = json!({"file":null,"symbol":null});
        selection[selector] = id;
        let error = peer.analyze(action, &selection).unwrap_err();
        assert!(error.to_string().contains(marker), "{action}: {error}");
        assert_eq!(peer.frames(method).len(), requests);
        assert_eq!(peer.frames("callHierarchy/outgoingCalls").len(), traversals);
        assert!(peer.frames("textDocument/didChange").is_empty());
        assert!(peer.frames("codeAction/resolve").is_empty());
        assert!(peer.frames("workspace/executeCommand").is_empty());
        assert_eq!(std::fs::read_to_string(anchor).unwrap(), changed);
    }
}
