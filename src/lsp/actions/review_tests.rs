// Included inside actions::tests. Uses the real tool, transaction and stdio peer.

fn review_listing(tool: &LspTool, runtime: &asupersync::runtime::Runtime) -> Value {
    run(
        tool,
        runtime,
        json!({"action":"code_actions","file":"source.lspfixture","timeout":5}),
    )
    .unwrap()
    .details
    .unwrap()
}

fn review_preview(tool: &LspTool, runtime: &asupersync::runtime::Runtime) -> Value {
    let listing = review_listing(tool, runtime);
    run(
        tool,
        runtime,
        json!({"action":"code_actions","actionId":listing["actions"][0]["actionId"],"timeout":5}),
    )
    .unwrap()
    .details
    .unwrap()
}

fn review_approve(
    tool: &LspTool,
    runtime: &asupersync::runtime::Runtime,
    id: &Value,
) -> Result<ToolOutput> {
    run(
        tool,
        runtime,
        json!({"action":"code_actions","refactorId":id,"apply":true,"timeout":5}),
    )
}

fn review_read(root: &Path, file: &str) -> String {
    std::fs::read_to_string(root.join(file)).unwrap()
}

#[test]
fn action_review_approves_the_exact_inline_or_resolved_plan_once() {
    for mode in ["review-inline", "review-lazy"] {
        let temp = tempfile::tempdir().unwrap();
        let Some(tool) = fixture(temp.path(), mode) else {
            return;
        };
        let runtime = runtime();
        let preview = review_preview(&tool, &runtime);
        assert_eq!(preview["preview"], true);
        assert_eq!(preview["applied"], false);
        assert_eq!(preview["executedCommand"], Value::Null);
        assert_eq!(preview["files"].as_array().unwrap().len(), 2);
        assert_eq!(review_read(temp.path(), "source.lspfixture"), "old\n");
        assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "old\n");
        let id = &preview["refactorId"];
        for _ in 0..2 {
            let inspected = run(
                &tool,
                &runtime,
                json!({"action":"code_actions","refactorId":id}),
            )
            .unwrap()
            .details
            .unwrap();
            assert_eq!(inspected["workspaceEdit"], preview["workspaceEdit"]);
        }
        let applied = review_approve(&tool, &runtime, id).unwrap();
        assert!(!applied.is_error);
        let result = applied.details.unwrap();
        assert_eq!(result["applied"], true);
        assert_eq!(result["filesChanged"].as_array().unwrap().len(), 2);
        assert_eq!(result["serverEditRequests"], 0);
        assert_eq!(review_read(temp.path(), "source.lspfixture"), "fixed\n");
        assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "fixed\n");
        let calls = methods(temp.path());
        assert_eq!(
            calls
                .iter()
                .filter(|m| *m == "textDocument/codeAction")
                .count(),
            1
        );
        assert_eq!(
            calls.iter().filter(|m| *m == "codeAction/resolve").count(),
            usize::from(mode == "review-lazy")
        );
        assert!(!calls.iter().any(|m| m == "workspace/executeCommand"));
        assert!(lock(&tool.actions.active).is_none());
        assert!(
            review_approve(&tool, &runtime, id)
                .unwrap_err()
                .to_string()
                .contains("LSP_REFACTOR_STALE")
        );
    }
}

#[test]
fn action_review_fresh_query_preserves_selected_extraction_and_kind_filter() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = selection_fixture(temp.path(), "review-extract") else {
        return;
    };
    let runtime = runtime();
    let mut request = extract_request();
    request["query"] = json!("1");
    request["apply"] = json!(false);
    let preview = run(&tool, &runtime, request).unwrap().details.unwrap();
    assert_eq!(preview["title"], "Extract selected expression");
    assert_eq!(preview["kind"], "refactor.extract.function");
    assert_eq!(
        review_read(temp.path(), "source.lspfixture"),
        SELECTION_SOURCE
    );
    review_approve(&tool, &runtime, &preview["refactorId"]).unwrap();
    assert_eq!(
        review_read(temp.path(), "source.lspfixture"),
        SELECTION_RESULT
    );
    assert!(!temp.path().join("command-started").exists());
}

#[test]
fn action_review_detects_source_unopened_sibling_and_guard_only_drift() {
    for (mode, changed) in [
        ("review-lazy", "source.lspfixture"),
        ("review-lazy", "sibling.lspfixture"),
        ("review-guard", "source.lspfixture"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let Some(tool) = fixture(temp.path(), mode) else {
            return;
        };
        let runtime = runtime();
        let preview = review_preview(&tool, &runtime);
        std::fs::write(temp.path().join(changed), "external\n").unwrap();
        let error = review_approve(&tool, &runtime, &preview["refactorId"]).unwrap_err();
        assert!(
            error.to_string().contains("LSP_EDIT_CONFLICT"),
            "{mode}: {error}"
        );
        for path in ["source.lspfixture", "sibling.lspfixture"] {
            assert_eq!(
                review_read(temp.path(), path),
                if path == changed {
                    "external\n"
                } else {
                    "old\n"
                }
            );
        }
        assert!(
            review_approve(&tool, &runtime, &preview["refactorId"])
                .unwrap_err()
                .to_string()
                .contains("LSP_REFACTOR_STALE")
        );
    }
}

#[test]
fn action_review_preserves_listing_time_evidence_for_synchronized_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-known-sibling") else {
        return;
    };
    let runtime = runtime();
    let sibling = temp
        .path()
        .join("sibling.lspfixture")
        .canonicalize()
        .unwrap();
    runtime.block_on(tool.synced(&sibling)).unwrap();
    let listing = review_listing(&tool, &runtime);
    std::fs::write(&sibling, "external\n").unwrap();
    let error = run(
        &tool,
        &runtime,
        json!({"action":"code_actions","actionId":listing["actions"][0]["actionId"]}),
    )
    .unwrap_err();
    assert!(error.to_string().contains("LSP_EDIT_CONFLICT"), "{error}");
    assert_eq!(review_read(temp.path(), "source.lspfixture"), "old\n");
    assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "external\n");
}

#[test]
fn action_review_stages_ordered_resource_operations_without_creating_directories() {
    for conflict in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let Some(tool) = fixture(temp.path(), "review-resource") else {
            return;
        };
        let runtime = runtime();
        let preview = review_preview(&tool, &runtime);
        assert!(!temp.path().join("generated").exists());
        let destination = temp.path().join("generated/moved.lspfixture");
        if conflict {
            std::fs::create_dir(temp.path().join("generated")).unwrap();
            std::fs::write(&destination, "external\n").unwrap();
            assert!(review_approve(&tool, &runtime, &preview["refactorId"]).is_err());
            assert_eq!(review_read(temp.path(), "source.lspfixture"), "old\n");
            assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "old\n");
            assert_eq!(std::fs::read_to_string(destination).unwrap(), "external\n");
        } else {
            review_approve(&tool, &runtime, &preview["refactorId"]).unwrap();
            assert_eq!(review_read(temp.path(), "source.lspfixture"), "fixed\n");
            assert!(!temp.path().join("sibling.lspfixture").exists());
            assert_eq!(std::fs::read_to_string(destination).unwrap(), "old\n");
        }
    }
}

#[test]
fn action_review_never_previews_only_the_inline_half_of_a_command() {
    for mode in [
        "review-command-inline",
        "review-command-lazy",
        "review-command-only",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let Some(tool) = fixture(temp.path(), mode) else {
            return;
        };
        let runtime = runtime();
        let error = run(
            &tool,
            &runtime,
            json!({"action":"code_actions","file":"source.lspfixture","query":"1","apply":false}),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("LSP_ACTION_NOT_PREVIEWABLE"),
            "{error}"
        );
        assert_eq!(review_read(temp.path(), "source.lspfixture"), "old\n");
        assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "old\n");
        assert!(lock(&tool.actions.active).is_none());
        assert!(!temp.path().join("command-started").exists());
        if mode != "review-command-only" {
            let output = run(&tool, &runtime, json!({"action":"code_actions","file":"source.lspfixture","query":"1","apply":true})).unwrap();
            assert!(!output.is_error);
            assert!(temp.path().join("command-started").exists());
        }
    }
}

#[test]
fn action_review_rejects_bad_resolution_without_mutating_any_target() {
    for (mode, expected) in [
        ("review-stale", "LSP_EDIT_CONFLICT"),
        ("review-changed", "LSP_ACTION_CHANGED"),
        ("review-malformed", "LSP_EDIT_MALFORMED"),
        ("review-error", "refactor resolution failed"),
        ("review-disabled", "LSP_ACTION_DISABLED"),
        ("review-drift", "LSP_EDIT_CONFLICT"),
        ("review-oversized", "LSP_EDIT_LIMIT"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let Some(tool) = fixture(temp.path(), mode) else {
            return;
        };
        let error = run(&tool, &runtime(), json!({"action":"code_actions","file":"source.lspfixture","query":"1","apply":false,"timeout":5})).unwrap_err();
        assert!(error.to_string().contains(expected), "{mode}: {error}");
        assert_eq!(
            review_read(temp.path(), "source.lspfixture"),
            if mode == "review-drift" {
                "external\n"
            } else {
                "old\n"
            }
        );
        assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "old\n");
        assert!(!temp.path().join("command-started").exists());
    }
}

#[test]
fn action_review_scope_checks_precede_reading_server_selected_paths() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    let Some(tool) = fixture(&root, "review-scope") else {
        return;
    };
    // The escaping target deliberately does not exist. Scope, not file I/O,
    // must be the reason for rejecting this server response.
    let error = run(
        &tool,
        &runtime(),
        json!({"action":"code_actions","file":"source.lspfixture","query":"1","apply":false}),
    )
    .unwrap_err();
    assert!(error.to_string().contains("LSP_EDIT_SCOPE"), "{error}");
    assert_eq!(review_read(&root, "source.lspfixture"), "old\n");
    assert!(!temp.path().join("outside.lspfixture").exists());
}

#[test]
fn action_review_resolution_does_not_authorize_unsolicited_callbacks() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-probe") else {
        return;
    };
    let runtime = runtime();
    let preview = review_preview(&tool, &runtime);
    let probe: Value =
        serde_json::from_str(&review_read(temp.path(), "review-probe.json")).unwrap();
    assert_eq!(probe["applied"], false);
    assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "old\n");
    assert!(lock(&tool.actions.active).is_none());
    review_approve(&tool, &runtime, &preview["refactorId"]).unwrap();
}

#[test]
fn action_review_rejects_overrides_and_wrong_action_without_consuming_the_plan() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-inline") else {
        return;
    };
    let runtime = runtime();
    let preview = review_preview(&tool, &runtime);
    for extra in [
        json!({"action":"rename"}),
        json!({"file":"source.lspfixture"}),
        json!({"query":"1"}),
        json!({"actionId":"other"}),
        json!({"only":["refactor"]}),
    ] {
        let mut request =
            json!({"action":"code_actions","refactorId":preview["refactorId"],"apply":true});
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(
            run(&tool, &runtime, request)
                .unwrap_err()
                .to_string()
                .contains("LSP_USAGE")
        );
    }
    review_approve(&tool, &runtime, &preview["refactorId"]).unwrap();
}

#[test]
fn action_review_new_listing_reload_and_close_reopen_retire_old_plans() {
    for retirement in ["listing", "reload", "incarnation"] {
        let temp = tempfile::tempdir().unwrap();
        let Some(tool) = fixture(temp.path(), "review-inline") else {
            return;
        };
        let runtime = runtime();
        let preview = review_preview(&tool, &runtime);
        match retirement {
            "listing" => {
                review_listing(&tool, &runtime);
            }
            "reload" => {
                run(&tool, &runtime, json!({"action":"reload"})).unwrap();
            }
            _ => {
                let source = temp
                    .path()
                    .join("source.lspfixture")
                    .canonicalize()
                    .unwrap();
                let (uri, entry) = runtime.block_on(tool.synced(&source)).unwrap();
                entry.client.invalidate(&uri);
                runtime.block_on(tool.synced(&source)).unwrap();
            }
        }
        assert!(
            review_approve(&tool, &runtime, &preview["refactorId"]).is_err(),
            "{retirement}"
        );
        assert_eq!(review_read(temp.path(), "source.lspfixture"), "old\n");
    }
}

#[test]
fn action_review_admission_rejects_ambiguous_selectors_before_server_start() {
    let temp = tempfile::tempdir().unwrap();
    let tool = LspTool::new(temp.path(), None);
    let runtime = runtime();
    for extra in [
        json!({"actionId":""}),
        json!({"actionId":"x".repeat(129)}),
        json!({"actionId":"id","query":"1"}),
        json!({"query":" "}),
        json!({"query":"x".repeat(1025)}),
        json!({"newName":"ignored"}),
        json!({"method":"workspace/executeCommand"}),
        json!({"limit":1}),
    ] {
        let mut request = json!({"action":"code_actions","file":"missing.rs","apply":false});
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(
            run(&tool, &runtime, request)
                .unwrap_err()
                .to_string()
                .contains("LSP_USAGE")
        );
    }
    assert!(tool.registry.status().is_empty());
}

#[test]
fn action_review_missing_io_authority_blocks_listing_before_file_access() {
    let temp = tempfile::tempdir().unwrap();
    let tool = LspTool::new(temp.path(), None);
    runtime().block_on(async {
        let restricted = asupersync::Cx::for_request().restrict::<asupersync::cx::cap::None>();
        let _guard = restricted.set_current_restricted();
        let error = tool
            .execute(
                "restricted-review",
                json!({"action":"code_actions","file":"missing.rs"}),
                None,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("LSP_EDIT_PERMISSION"), "{error}");
    });
    assert!(tool.registry.status().is_empty());
}

#[test]
fn action_review_dropping_pending_resolution_cancels_and_releases_tool_lane() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-stall") else {
        return;
    };
    let runtime = runtime();
    runtime.block_on(async {
        let mut pending = Box::pin(tool.execute("review-drop", json!({"action":"code_actions","file":"source.lspfixture","query":"1","apply":false,"timeout":20}), None));
        let owner = AgentCx::for_current_or_request();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !temp.path().join("resolve-started").exists() {
            assert!(std::time::Instant::now() < deadline, "resolver never started");
            assert!(futures::poll!(pending.as_mut()).is_pending());
            owner.time().sleep(std::time::Duration::from_millis(10)).await;
        }
        drop(pending);
    });
    // A server-roundtrip barrier also drains the queued cancellation frame.
    run(
        &tool,
        &runtime,
        json!({"action":"request","file":"source.lspfixture","method":"test/versions","timeout":5}),
    )
    .unwrap();
    assert!(
        methods(temp.path())
            .iter()
            .any(|method| method == "$/cancelRequest")
    );
    assert!(lock(&tool.actions.active).is_none());
    assert_eq!(review_read(temp.path(), "source.lspfixture"), "old\n");
}

#[test]
fn action_review_pull_only_quickfix_fetches_diagnostic_context_before_listing() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-pull") else {
        return;
    };
    let runtime = runtime();
    let listing = review_listing(&tool, &runtime);
    assert_eq!(listing["diagnosticsSource"], "pull");
    assert_eq!(listing["diagnosticCount"], 1);
    assert_eq!(listing["actions"][0]["kind"], "quickfix");
    let calls = requests(temp.path());
    let pull = calls
        .iter()
        .position(|call| call["method"] == "textDocument/diagnostic")
        .unwrap();
    let action = calls
        .iter()
        .position(|call| call["method"] == "textDocument/codeAction")
        .unwrap();
    assert!(pull < action);
    assert_eq!(
        calls[action]["params"]["context"]["diagnostics"][0]["data"]["opaque"][0],
        "λ"
    );
    let preview = run(
        &tool,
        &runtime,
        json!({"action":"code_actions","actionId":listing["actions"][0]["actionId"]}),
    )
    .unwrap()
    .details
    .unwrap();
    review_approve(&tool, &runtime, &preview["refactorId"]).unwrap();
    assert_eq!(review_read(temp.path(), "source.lspfixture"), "fixed\n");
    assert_eq!(
        methods(temp.path())
            .iter()
            .filter(|m| *m == "textDocument/diagnostic")
            .count(),
        1
    );
}

#[test]
fn action_review_fresh_quickfix_query_also_pulls_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-pull") else {
        return;
    };
    let runtime = runtime();
    let preview = run(
        &tool,
        &runtime,
        json!({"action":"code_actions","file":"source.lspfixture",
        "query":"1","only":["quickfix"],"apply":false}),
    )
    .unwrap()
    .details
    .unwrap();
    assert_eq!(preview["kind"], "quickfix");
    review_approve(&tool, &runtime, &preview["refactorId"]).unwrap();
    assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "fixed\n");
}

#[test]
fn action_review_explicit_empty_and_unchanged_diagnostic_reports_remain_valid() {
    for mode in ["review-pull", "review-pull-empty"] {
        let temp = tempfile::tempdir().unwrap();
        let Some(tool) = fixture(temp.path(), mode) else {
            return;
        };
        let runtime = runtime();
        for _ in 0..2 {
            let listing = review_listing(&tool, &runtime);
            assert_eq!(
                listing["diagnosticCount"],
                usize::from(mode == "review-pull")
            );
        }
        let cached = run(
            &tool,
            &runtime,
            json!({"action":"code_actions","file":"source.lspfixture","only":["refactor.inline"]}),
        )
        .unwrap()
        .details
        .unwrap();
        assert_eq!(cached["diagnosticsSource"], "cache");
        assert_eq!(cached["diagnosticCount"], usize::from(mode == "review-pull"));
        let calls = requests(temp.path());
        let pulls: Vec<_> = calls
            .iter()
            .filter(|call| call["method"] == "textDocument/diagnostic")
            .collect();
        assert_eq!(pulls.len(), 2);
        assert!(pulls[0]["params"].get("previousResultId").is_none());
        assert_eq!(pulls[1]["params"]["previousResultId"], "review-report");
    }
}

#[test]
fn action_review_resynchronized_source_does_not_reuse_retired_diagnostic_result_id() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-pull") else {
        return;
    };
    let runtime = runtime();
    review_listing(&tool, &runtime);
    std::fs::write(temp.path().join("source.lspfixture"), "new\n").unwrap();
    review_listing(&tool, &runtime);
    let calls = requests(temp.path());
    let pulls: Vec<_> = calls
        .iter()
        .filter(|call| call["method"] == "textDocument/diagnostic")
        .collect();
    assert_eq!(pulls.len(), 2);
    assert!(
        pulls
            .iter()
            .all(|call| call["params"].get("previousResultId").is_none())
    );
    let actions: Vec<_> = calls
        .iter()
        .filter(|call| call["method"] == "textDocument/codeAction")
        .collect();
    assert_ne!(
        actions[0]["params"]["context"]["diagnostics"][0]["data"],
        actions[1]["params"]["context"]["diagnostics"][0]["data"]
    );
}

#[test]
fn action_review_failed_malformed_or_drifted_pull_does_not_dispatch_code_action() {
    for (mode, expected) in [
        ("review-pull-error", "diagnostic computation failed"),
        ("review-pull-malformed", "LSP_DIAGNOSTIC_REPORT"),
        ("review-pull-drift", "LSP_EDIT_CONFLICT"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let Some(tool) = fixture(temp.path(), mode) else {
            return;
        };
        let error = run(&tool, &runtime(), json!({"action":"code_actions","file":"source.lspfixture","query":"1","apply":true,"timeout":5})).unwrap_err();
        assert!(error.to_string().contains(expected), "{mode}: {error}");
        assert!(
            !methods(temp.path())
                .iter()
                .any(|m| m == "textDocument/codeAction" || m == "workspace/executeCommand")
        );
        assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "old\n");
    }
}

#[test]
fn action_review_pull_diagnostics_cannot_open_a_command_callback_window() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-pull-probe") else {
        return;
    };
    let runtime = runtime();
    let listing = review_listing(&tool, &runtime);
    assert_eq!(listing["diagnosticCount"], 1);
    let result: Value = serde_json::from_str(&review_read(temp.path(), "pull-probe.json")).unwrap();
    assert_eq!(result["applied"], false);
    assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "old\n");
    assert!(lock(&tool.actions.active).is_none());
}

#[test]
fn action_review_cancelled_diagnostic_pull_never_reaches_action_computation() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-pull-stall") else {
        return;
    };
    let runtime = runtime();
    runtime.block_on(async {
        let mut pending = Box::pin(tool.execute("pull-drop", json!({"action":"code_actions","file":"source.lspfixture","query":"1","apply":true,"timeout":20}), None));
        let owner = AgentCx::for_current_or_request();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !temp.path().join("pull-started").exists() {
            assert!(std::time::Instant::now() < deadline, "diagnostic pull never started");
            assert!(futures::poll!(pending.as_mut()).is_pending());
            owner.time().sleep(std::time::Duration::from_millis(10)).await;
        }
        drop(pending);
    });
    run(
        &tool,
        &runtime,
        json!({"action":"request","file":"source.lspfixture","method":"test/versions","timeout":5}),
    )
    .unwrap();
    let calls = methods(temp.path());
    assert!(calls.iter().any(|m| m == "$/cancelRequest"));
    assert!(!calls.iter().any(|m| m == "textDocument/codeAction"));
    assert_eq!(review_read(temp.path(), "source.lspfixture"), "old\n");
}

#[test]
fn action_review_push_only_servers_keep_cached_context_without_pulling() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-lazy") else {
        return;
    };
    let listing = review_listing(&tool, &runtime());
    assert_eq!(listing["diagnosticsSource"], "cache");
    assert_eq!(listing["diagnosticCount"], 0);
    assert!(
        !methods(temp.path())
            .iter()
            .any(|m| m == "textDocument/diagnostic")
    );
}

#[test]
fn action_review_waits_for_replacement_push_after_a_dependency_changes() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-push-refresh") else {
        return;
    };
    let runtime = runtime();
    let sibling = temp
        .path()
        .join("sibling.lspfixture")
        .canonicalize()
        .unwrap();
    runtime.block_on(tool.synced(&sibling)).unwrap();
    let initial = run(
        &tool,
        &runtime,
        json!({"action":"diagnostics","file":"source.lspfixture","timeout":5}),
    )
    .unwrap()
    .details
    .unwrap();
    assert_eq!(initial["diagnostics"][0]["message"], "old");

    std::fs::write(&sibling, "changed\n").unwrap();
    let listing = review_listing(&tool, &runtime);
    assert_eq!(listing["diagnosticCount"], 1);
    assert_eq!(listing["actions"][0]["title"], "changed");

    std::fs::write(&sibling, "clean\n").unwrap();
    let clean = review_listing(&tool, &runtime);
    assert_eq!(clean["diagnosticCount"], 0);
    assert_eq!(clean["count"], 0);
    assert!(
        !methods(temp.path())
            .iter()
            .any(|method| method == "textDocument/diagnostic")
    );
}

#[test]
fn refactoring_only_actions_reach_a_server_that_does_not_repeat_its_push() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-push-once") else {
        return;
    };
    let runtime = runtime();
    let sibling = temp
        .path()
        .join("sibling.lspfixture")
        .canonicalize()
        .unwrap();
    runtime.block_on(tool.synced(&sibling)).unwrap();
    let initial = run(
        &tool,
        &runtime,
        json!({"action":"diagnostics","file":"source.lspfixture","timeout":5}),
    )
    .unwrap()
    .details
    .unwrap();
    assert_eq!(initial["diagnostics"][0]["message"], "old");
    let fresh = run(
        &tool,
        &runtime,
        json!({"action":"code_actions","file":"source.lspfixture","timeout":5,
            "only":["refactor.extract"]}),
    )
    .unwrap()
    .details
    .unwrap();
    assert_eq!(fresh["diagnosticCount"], 1);
    assert_eq!(fresh["count"], 1);

    std::fs::write(sibling, "changed\n").unwrap();

    let listing = run(
        &tool,
        &runtime,
        json!({"action":"code_actions","file":"source.lspfixture","timeout":5,
            "only":["refactor","source.organizeImports"]}),
    )
    .unwrap()
    .details
    .unwrap();
    assert_eq!(listing["diagnosticCount"], 0);
    assert_eq!(listing["actions"][0]["title"], "Extract selection");
    assert_eq!(listing["actions"][1]["title"], "Organize imports");

    // The independent listing did not turn the missing report into a known
    // empty one. A mixed request must still wait, never dispatch a stale fix.
    let missing = run(
        &tool,
        &runtime,
        json!({"action":"code_actions","file":"source.lspfixture","timeout":1,
            "only":["refactor.extract","quickfix"]}),
    )
    .unwrap_err();
    assert!(missing.to_string().contains("LSP_TIMEOUT"), "{missing}");
    assert_eq!(
        methods(temp.path())
            .iter()
            .filter(|method| *method == "textDocument/codeAction")
            .count(),
        2
    );
}

#[test]
fn a_failing_pull_provider_can_still_compute_an_independent_refactor() {
    let temp = tempfile::tempdir().unwrap();
    let Some(tool) = fixture(temp.path(), "review-pull-refactor") else {
        return;
    };
    let runtime = runtime();
    let request = |only: &str| {
        run(
            &tool,
            &runtime,
            json!({"action":"code_actions","file":"source.lspfixture","timeout":5,"only":[only]}),
        )
    };
    let failure = request("quickfix").unwrap_err();
    assert!(failure.to_string().contains("diagnostic computation failed"));
    let listing = request("refactor.rewrite").unwrap().details.unwrap();
    assert_eq!(listing["diagnosticsSource"], "cache");
    assert_eq!(listing["diagnosticCount"], 0);
    assert_eq!(listing["actions"][0]["title"], "Rewrite selection");
    let calls = methods(temp.path());
    assert_eq!(
        calls.iter()
            .filter(|m| *m == "textDocument/diagnostic")
            .count(),
        1
    );
    assert_eq!(
        calls.iter()
            .filter(|m| *m == "textDocument/codeAction")
            .count(),
        1
    );
}

#[test]
fn action_review_failed_refresh_never_reuses_cached_diagnostics_or_action_handles() {
    for mode in ["review-pull-error-after", "review-pull-malformed-after"] {
        let temp = tempfile::tempdir().unwrap();
        let Some(tool) = fixture(temp.path(), mode) else {
            return;
        };
        let runtime = runtime();
        let first = review_listing(&tool, &runtime);
        let id = &first["actions"][0]["actionId"];
        let error = run(
            &tool,
            &runtime,
            json!({"action":"code_actions",
            "file":"source.lspfixture","query":"1","apply":true,"timeout":5}),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(if mode == "review-pull-error-after" {
                    "diagnostic computation failed"
                } else {
                    "LSP_DIAGNOSTIC_REPORT"
                }),
            "{error}"
        );
        let expired = run(
            &tool,
            &runtime,
            json!({"action":"code_actions","actionId":id,"apply":true}),
        )
        .unwrap_err();
        assert!(
            expired.to_string().contains("LSP_ACTION_EXPIRED"),
            "{expired}"
        );
        let calls = methods(temp.path());
        assert_eq!(
            calls
                .iter()
                .filter(|m| *m == "textDocument/codeAction")
                .count(),
            1
        );
        assert!(
            !calls
                .iter()
                .any(|m| m == "codeAction/resolve" || m == "workspace/executeCommand")
        );
        assert_eq!(review_read(temp.path(), "source.lspfixture"), "old\n");
        assert_eq!(review_read(temp.path(), "sibling.lspfixture"), "old\n");
    }
}
