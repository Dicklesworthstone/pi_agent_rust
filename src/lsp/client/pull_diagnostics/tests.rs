use super::super::test_server::Fixture;
use super::*;
use std::path::{Path, PathBuf};

fn diagnostic(message: &str) -> Value {
    json!({
        "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},
        "severity":1,"message":message,"source":"fixture"
    })
}

fn revision() -> Revision {
    Revision {
        version: 1,
        hash: 7,
    }
}

fn peer(root: &Path) -> Option<Fixture> {
    Fixture::connect(
        root,
        json!({
            "textDocumentSync":1,
            "diagnosticProvider":{"identifier":"fixture-diagnostics","interFileDependencies":false,"workspaceDiagnostics":false}
        }),
    )
}

fn source(peer: &Fixture, root: &Path, content: &str) -> (PathBuf, String) {
    let path = root.join("source.rs");
    std::fs::write(&path, content).unwrap();
    let path = path.canonicalize().unwrap();
    let uri = peer.client.ensure_synced(&path, "rust").unwrap();
    (path, uri)
}

fn refresh(peer: &Fixture, uri: &str) -> Result<()> {
    peer.runtime.block_on(
        peer.client
            .refresh_document_diagnostics(uri, Duration::from_secs(5)),
    )
}

#[test]
fn full_and_unchanged_reports_preserve_opaque_ids_and_require_a_baseline() {
    let full = parse_report(
        &json!({"kind":"full","resultId":"","items":[diagnostic("broken")]}),
        revision(),
        None,
    )
    .unwrap();
    assert_eq!(full.result_id.as_deref(), Some(""));
    let unchanged = parse_report(
        &json!({"kind":"unchanged","resultId":"next +/="}),
        revision(),
        Some(&full),
    )
    .unwrap();
    assert!(Arc::ptr_eq(&full.items, &unchanged.items));
    assert_eq!(unchanged.result_id.as_deref(), Some("next +/="));
    assert!(
        parse_report(
            &json!({"kind":"unchanged","resultId":"id"}),
            revision(),
            None
        )
        .is_err()
    );
    let other = Revision {
        version: 2,
        ..revision()
    };
    assert!(
        parse_report(
            &json!({"kind":"unchanged","resultId":"id"}),
            other,
            Some(&full)
        )
        .is_err()
    );
    let no_id = parse_report(&json!({"kind":"full","items":[]}), revision(), None).unwrap();
    assert!(
        parse_report(
            &json!({"kind":"unchanged","resultId":"id"}),
            revision(),
            Some(&no_id)
        )
        .is_err()
    );
}

#[test]
fn malformed_reports_do_not_become_clean_diagnostic_results() {
    for raw in [
        Value::Null,
        json!({}),
        json!({"kind":"other","items":[]}),
        json!({"kind":"full"}),
        json!({"kind":"full","items":null}),
        json!({"kind":"full","items":[{"message":"missing range"}]}),
        json!({"kind":"full","items":[{"range":{"start":{"line":2,"character":0},"end":{"line":0,"character":0}},"message":"inverted"}]}),
        json!({"kind":"full","items":[],"resultId":null}),
        json!({"kind":"unchanged"}),
        json!({"kind":"unchanged","resultId":"id","items":[]}),
    ] {
        assert!(
            parse_report(&raw, revision(), None).is_err(),
            "accepted {raw}"
        );
    }
}

#[test]
fn item_byte_and_result_id_limits_apply_before_retaining_reports() {
    assert!(
        parse_report(
            &json!({"kind":"full","items":vec![diagnostic("x"); MAX_REPORT_ITEMS + 1]}),
            revision(),
            None
        )
        .is_err()
    );
    assert!(
        parse_report(
            &json!({"kind":"full","items":[diagnostic(&"x".repeat(MAX_REPORT_BYTES))]}),
            revision(),
            None
        )
        .is_err()
    );
    assert!(
        parse_report(
            &json!({"kind":"full","items":[],"resultId":"x".repeat(MAX_RESULT_ID_BYTES + 1)}),
            revision(),
            None
        )
        .is_err()
    );
    let value = json!(["☃"]);
    let size = serde_json::to_vec(&value).unwrap().len();
    assert_eq!(encoded_size(&value, size).unwrap(), size);
    assert!(encoded_size(&value, size - 1).is_err());
}

#[test]
fn report_cache_bounds_count_and_bytes_and_does_not_reuse_changed_versions() {
    let mut cache = ReportCache::default();
    let report = parse_report(
        &json!({"kind":"full","items":[],"resultId":"id"}),
        revision(),
        None,
    )
    .unwrap();
    for i in 0..MAX_REPORTS {
        assert!(cache.insert(i.to_string(), report.clone()).is_empty());
    }
    assert_eq!(cache.insert("extra".to_string(), report.clone()), vec!["0"]);
    assert_eq!(cache.reports.len(), MAX_REPORTS);
    assert!(cache.previous("extra", revision()).is_some());
    assert!(
        cache
            .previous(
                "extra",
                Revision {
                    version: 2,
                    ..revision()
                }
            )
            .is_none()
    );
    let large = Report {
        bytes: MAX_CACHE_BYTES / 2 + 1,
        ..report
    };
    cache.insert("large-a".to_string(), large.clone());
    let removed = cache.insert("large-b".to_string(), large);
    assert!(removed.contains(&"large-a".to_string()));
    assert!(cache.bytes <= MAX_CACHE_BYTES);
}

#[test]
fn pull_only_server_populates_existing_diagnostics_surface_and_reuses_result_ids() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = peer(temp.path()) else {
        return;
    };
    let (_, uri) = source(&peer, temp.path(), "broken");
    peer.configure(json!({"textDocument/diagnostic":[
        {"result":{"kind":"full","resultId":"","items":[diagnostic("broken")]}},
        {"result":{"kind":"unchanged","resultId":"second +/="}},
        {"result":{"kind":"full","resultId":"third","items":[]}}
    ]}));
    assert!(
        peer.runtime.block_on(
            peer.client
                .wait_for_diagnostics(&uri, Duration::from_secs(5))
        )
    );
    assert_eq!(
        peer.client.diagnostics_snapshot()[&uri][0]["message"],
        "broken"
    );
    refresh(&peer, &uri).unwrap();
    assert_eq!(peer.client.diagnostics_snapshot()[&uri].len(), 1);
    refresh(&peer, &uri).unwrap();
    assert!(peer.client.diagnostics_snapshot()[&uri].is_empty());
    let frames = peer.frames();
    let pulls: Vec<_> = frames
        .iter()
        .filter(|frame| frame["method"] == "textDocument/diagnostic")
        .collect();
    assert_eq!(pulls.len(), 3);
    assert_eq!(pulls[0]["params"]["identifier"], "fixture-diagnostics");
    assert!(pulls[0]["params"].get("previousResultId").is_none());
    assert_eq!(pulls[1]["params"]["previousResultId"], "");
    assert_eq!(pulls[2]["params"]["previousResultId"], "second +/=");
    let init = frames
        .iter()
        .find(|frame| frame["method"] == "initialize")
        .unwrap();
    assert_eq!(
        init["params"]["capabilities"]["textDocument"]["diagnostic"]["dynamicRegistration"],
        false
    );
    assert_eq!(
        init["params"]["capabilities"]["textDocument"]["diagnostic"]["relatedDocumentSupport"],
        false
    );
}

#[test]
fn notification_loss_during_pull_rejects_old_reports_and_recovers() {
    for stale in [
        json!({"kind":"full","resultId":"stale","items":[]}),
        json!({"kind":"unchanged","resultId":"stale"}),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let Some(peer) = peer(temp.path()) else {
            return;
        };
        let (_, uri) = source(&peer, temp.path(), "source");
        let fresh_error = diagnostic("server found an error");
        peer.configure(json!({"textDocument/diagnostic":[
            {"result":{"kind":"full","resultId":"baseline","items":[]}},
            {"hold":true},
            {"result":{"kind":"full","resultId":"fresh","items":[fresh_error]}},
            {"result":{"kind":"unchanged","resultId":"verified"}}
        ]}));
        refresh(&peer, &uri).unwrap();
        assert!(peer.client.diagnostics_snapshot()[&uri].is_empty());

        let error = peer
            .runtime
            .block_on(async {
                let mut pending = Box::pin(
                    peer.client
                        .refresh_document_diagnostics(&uri, Duration::from_secs(5)),
                );
                assert!(futures::poll!(pending.as_mut()).is_pending());
                peer.client
                    .call_no_wait_notify("test/release", json!({"result":stale}))
                    .expect("release old diagnostic response");

                // Leave the pull future unpolled until the transport reader
                // has buffered its response and dropped a later error push.
                let mut flood = vec![
                    json!({
                        "jsonrpc":"2.0","method":"window/logMessage",
                        "params":{"type":3,"message":"server is analyzing"}
                    });
                    1024
                ];
                flood.push(json!({
                    "jsonrpc":"2.0","method":"textDocument/publishDiagnostics",
                    "params":{"uri":uri,"diagnostics":[fresh_error]}
                }));
                let (id, response) = peer
                    .client
                    .rpc
                    .request("test/notifications", json!({"notifications":flood}))
                    .expect("notification batch request");
                crate::lsp::jsonrpc::await_completion(response, Duration::from_secs(5), || {
                    peer.client.rpc.cancel_request(id);
                })
                .await
                .expect("notification batch acknowledgement")
                .expect("notification batch succeeded");
                assert_eq!(peer.client.dropped_notifications(), 1);
                pending.await
            })
            .expect_err("a pre-loss response must not restore a clean report");
        assert!(error.to_string().contains("LSP_DIAGNOSTICS_PENDING"));
        assert!(error.to_string().contains("notifications were lost"));
        assert!(!peer.client.diagnostics_snapshot().contains_key(&uri));
        assert!(peer.client.is_alive());

        // The refused result must not replace the previous opaque result ID.
        // A new request can revalidate that baseline after the loss boundary.
        refresh(&peer, &uri).unwrap();
        assert_eq!(
            peer.client.diagnostics_snapshot()[&uri],
            vec![fresh_error.clone()]
        );
        refresh(&peer, &uri).unwrap();
        assert_eq!(peer.client.diagnostics_snapshot()[&uri], vec![fresh_error]);
        let frames = peer.frames();
        let pulls: Vec<_> = frames
            .iter()
            .filter(|frame| frame["method"] == "textDocument/diagnostic")
            .collect();
        assert_eq!(pulls.len(), 4);
        assert_eq!(pulls[1]["params"]["previousResultId"], "baseline");
        assert_eq!(pulls[2]["params"]["previousResultId"], "baseline");
        assert_eq!(pulls[3]["params"]["previousResultId"], "fresh");
        assert_eq!(peer.client.dropped_notifications(), 1);
        assert!(peer.client.is_alive());
    }
}

#[test]
fn a_peer_edit_invalidates_an_inflight_pull_but_preserves_its_exact_previous_result_id() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = Fixture::connect(
        temp.path(),
        json!({
            "textDocumentSync":1,
            "diagnosticProvider":{
                "identifier":"dependent-diagnostics",
                "interFileDependencies":true,"workspaceDiagnostics":false
            }
        }),
    ) else {
        return;
    };
    let dependency = temp.path().join("dependency.rs");
    std::fs::write(&dependency, "before").unwrap();
    peer.client.ensure_synced(&dependency, "rust").unwrap();
    let (path, uri) = source(&peer, temp.path(), "unchanged source");
    peer.configure(json!({"textDocument/diagnostic":[
        {"result":{"kind":"full","resultId":"baseline +/=","items":[]}},
        {"hold":true},
        {"result":{"kind":"full","resultId":"fresh","items":[diagnostic("fresh context")]}},
        {"result":{"kind":"unchanged","resultId":"revalidated"}}
    ]}));
    refresh(&peer, &uri).unwrap();
    let version = peer.client.document_snapshots()[&path].version;
    let error = peer
        .runtime
        .block_on(async {
            let mut pending = Box::pin(
                peer.client
                    .refresh_document_diagnostics(&uri, Duration::from_secs(5)),
            );
            assert!(futures::poll!(pending.as_mut()).is_pending());
            std::fs::write(&dependency, "after").unwrap();
            peer.client.ensure_synced(&dependency, "rust").unwrap();
            assert!(!peer.client.diagnostics_snapshot().contains_key(&uri));
            peer.client
                .call_no_wait_notify(
                    "test/release",
                    json!({"result":{"kind":"unchanged","resultId":"obsolete"}}),
                )
                .unwrap();
            pending.await
        })
        .expect_err("a pull started before the dependency update is not fresh evidence");
    assert!(
        error.to_string().contains("LSP_DIAGNOSTICS_PENDING"),
        "{error}"
    );
    assert!(!peer.client.diagnostics_snapshot().contains_key(&uri));
    assert_eq!(
        peer.client.document_snapshots()[&path].version,
        version,
        "a pull refresh does not need a synthetic anchor revision"
    );
    refresh(&peer, &uri).unwrap();
    assert_eq!(
        peer.client.diagnostics_snapshot()[&uri],
        vec![diagnostic("fresh context")]
    );
    refresh(&peer, &uri).unwrap();
    assert_eq!(
        peer.client.diagnostics_snapshot()[&uri],
        vec![diagnostic("fresh context")]
    );
    let frames = peer.frames();
    let pulls: Vec<_> = frames
        .iter()
        .filter(|frame| frame["method"] == "textDocument/diagnostic")
        .collect();
    assert_eq!(pulls.len(), 4);
    assert_eq!(pulls[1]["params"]["previousResultId"], "baseline +/=");
    assert_eq!(pulls[2]["params"]["previousResultId"], "baseline +/=");
    assert_eq!(pulls[3]["params"]["previousResultId"], "fresh");
}

#[test]
fn accepted_push_during_pull_invalidates_only_the_affected_document() {
    for (push_case, refuse) in [
        ("current", true),
        ("unversioned", true),
        ("stale", false),
        ("other", false),
    ] {
        for candidate in [
            json!({"kind":"full","resultId":"candidate","items":[]}),
            json!({"kind":"unchanged","resultId":"candidate"}),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let Some(peer) = peer(temp.path()) else {
                return;
            };
            let (path, uri) = source(&peer, temp.path(), "before");
            std::fs::write(&path, "after").unwrap();
            peer.client.ensure_synced(&path, "rust").unwrap();
            let snapshots = peer.client.document_snapshots();
            let version = snapshots.values().next().unwrap().version;
            assert!(version > 1);
            let push_uri = if push_case == "other" {
                let other = temp.path().join("other.rs");
                std::fs::write(&other, "other source").unwrap();
                peer.client.ensure_synced(&other, "rust").unwrap()
            } else {
                uri.clone()
            };
            let push_error = diagnostic("later server push");
            let fresh_report = diagnostic("fresh pull report");
            let mut push = json!({
                "jsonrpc":"2.0","method":"textDocument/publishDiagnostics",
                "params":{"uri":push_uri,"diagnostics":[push_error]}
            });
            if push_case == "current" {
                push["params"]["version"] = json!(version);
            } else if push_case == "stale" {
                push["params"]["version"] = json!(version - 1);
            }
            peer.configure(json!({"textDocument/diagnostic":[
                {"result":{"kind":"full","resultId":"baseline","items":[]}},
                {"hold":true},
                {"result":{"kind":"full","resultId":"fresh","items":[fresh_report]}}
            ]}));
            refresh(&peer, &uri).unwrap();
            assert!(peer.client.diagnostics_snapshot()[&uri].is_empty());

            let outcome = peer.runtime.block_on(async {
                let mut pending = Box::pin(
                    peer.client
                        .refresh_document_diagnostics(&uri, Duration::from_secs(5)),
                );
                assert!(futures::poll!(pending.as_mut()).is_pending());
                peer.client
                    .call_no_wait_notify("test/release", json!({"result":candidate}))
                    .expect("release buffered pull response");
                // The old response precedes this push on the wire. Await its
                // separate acknowledgement while the pull stays unpolled.
                let (id, response) = peer
                    .client
                    .rpc
                    .request("test/notifications", json!({"notifications":[push]}))
                    .expect("push notification request");
                crate::lsp::jsonrpc::await_completion(response, Duration::from_secs(5), || {
                    peer.client.rpc.cancel_request(id);
                })
                .await
                .expect("push acknowledgement")
                .expect("push succeeded");
                assert_eq!(peer.client.dropped_notifications(), 0);
                pending.await
            });
            if refuse {
                let error = outcome.expect_err("accepted target push must invalidate old pull");
                assert!(error.to_string().contains("LSP_DIAGNOSTICS_PENDING"));
                assert!(error.to_string().contains("push arrived"));
                assert!(!peer.client.diagnostics_snapshot().contains_key(&uri));
            } else {
                outcome.expect("unrelated or rejected push must preserve the active pull");
                assert!(peer.client.diagnostics_snapshot()[&uri].is_empty());
            }

            refresh(&peer, &uri).unwrap();
            let snapshot = peer.client.diagnostics_snapshot();
            assert_eq!(snapshot[&uri], vec![fresh_report]);
            if push_case == "other" {
                assert_eq!(snapshot[&push_uri], vec![push_error]);
            }
            let frames = peer.frames();
            let pulls: Vec<_> = frames
                .iter()
                .filter(|frame| frame["method"] == "textDocument/diagnostic")
                .collect();
            assert_eq!(pulls.len(), 3);
            assert_eq!(pulls[1]["params"]["previousResultId"], "baseline");
            assert_eq!(
                pulls[2]["params"]["previousResultId"],
                if refuse { "baseline" } else { "candidate" }
            );
            assert_eq!(peer.client.dropped_notifications(), 0);
            assert!(peer.client.is_alive());
        }
    }
}

#[test]
fn resynchronized_source_does_not_send_or_accept_an_old_result_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = peer(temp.path()) else {
        return;
    };
    let (path, uri) = source(&peer, temp.path(), "before");
    peer.configure(json!({"textDocument/diagnostic":[
        {"result":{"kind":"full","resultId":"old","items":[diagnostic("old")]}},
        {"result":{"kind":"unchanged","resultId":"wrong"}},
        {"result":{"kind":"full","items":[diagnostic("new")]}}
    ]}));
    refresh(&peer, &uri).unwrap();
    std::fs::write(&path, "after").unwrap();
    peer.client.ensure_synced(&path, "rust").unwrap();
    assert!(refresh(&peer, &uri).is_err());
    assert!(!peer.client.diagnostics_snapshot().contains_key(&uri));
    refresh(&peer, &uri).unwrap();
    assert_eq!(
        peer.client.diagnostics_snapshot()[&uri][0]["message"],
        "new"
    );
    let frames = peer.frames();
    for frame in frames
        .iter()
        .filter(|frame| frame["method"] == "textDocument/diagnostic")
        .skip(1)
    {
        assert!(frame["params"].get("previousResultId").is_none());
    }
}

#[test]
fn late_report_for_a_changed_or_closed_document_is_not_published() {
    for close in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let Some(peer) = peer(temp.path()) else {
            return;
        };
        let (path, uri) = source(&peer, temp.path(), "before");
        peer.configure(json!({"textDocument/diagnostic":[{"hold":true}]}));
        peer.runtime.block_on(async {
            let mut pending = Box::pin(
                peer.client
                    .refresh_document_diagnostics(&uri, Duration::from_secs(5)),
            );
            assert!(futures::poll!(pending.as_mut()).is_pending());
            if close {
                peer.client.invalidate(&uri);
            } else {
                std::fs::write(&path, "after").unwrap();
                peer.client.ensure_synced(&path, "rust").unwrap();
            }
            peer.client
                .call_no_wait_notify(
                    "test/release",
                    json!({"result":{
                        "kind":"full","resultId":"stale","items":[diagnostic("stale")]
                    }}),
                )
                .unwrap();
            let error = pending.await.unwrap_err();
            assert!(error.to_string().contains("changed or closed"), "{error}");
        });
        assert!(!peer.client.diagnostics_snapshot().contains_key(&uri));
    }
}

#[test]
fn a_newer_pull_supersedes_an_inflight_report_even_before_lane_admission() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = peer(temp.path()) else {
        return;
    };
    let (_, uri) = source(&peer, temp.path(), "source");
    peer.configure(json!({"textDocument/diagnostic":[{"hold":true}]}));
    peer.runtime.block_on(async {
        let mut first = Box::pin(
            peer.client
                .refresh_document_diagnostics(&uri, Duration::from_secs(5)),
        );
        assert!(futures::poll!(first.as_mut()).is_pending());
        let mut second = Box::pin(
            peer.client
                .refresh_document_diagnostics(&uri, Duration::from_secs(5)),
        );
        assert!(futures::poll!(second.as_mut()).is_pending());
        drop(second);
        peer.client
            .call_no_wait_notify(
                "test/release",
                json!({"result":{
                    "kind":"full","items":[diagnostic("superseded")]
                }}),
            )
            .unwrap();
        assert!(first.await.unwrap_err().to_string().contains("superseded"));
    });
    assert!(!peer.client.diagnostics_snapshot().contains_key(&uri));
}

#[test]
fn failed_pull_preserves_previous_diagnostics_instead_of_clearing_them() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = peer(temp.path()) else {
        return;
    };
    let (_, uri) = source(&peer, temp.path(), "source");
    peer.configure(json!({"textDocument/diagnostic":[
        {"result":{"kind":"full","resultId":"old","items":[diagnostic("retain me")]}},
        {"result":{"kind":"full","items":null}},
        {"error":{"code":-32603,"message":"provider failed"}}
    ]}));
    refresh(&peer, &uri).unwrap();
    assert!(refresh(&peer, &uri).is_err());
    assert!(
        !peer.runtime.block_on(
            peer.client
                .wait_for_diagnostics(&uri, Duration::from_secs(5))
        )
    );
    assert_eq!(
        peer.client.diagnostics_snapshot()[&uri][0]["message"],
        "retain me"
    );
}

#[test]
fn unsupported_unsynchronized_and_zero_budget_pulls_never_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = Fixture::connect(temp.path(), json!({"textDocumentSync":1})) else {
        return;
    };
    let (_, uri) = source(&peer, temp.path(), "source");
    assert!(refresh(&peer, &uri).is_err());
    assert!(
        !peer
            .frames()
            .iter()
            .any(|frame| frame["method"] == "textDocument/diagnostic")
    );
    let Some(pull_peer) = self::peer(temp.path()) else {
        return;
    };
    assert!(refresh(&pull_peer, &uri).is_err());
    pull_peer
        .client
        .ensure_synced(&temp.path().join("source.rs"), "rust")
        .unwrap();
    assert!(
        pull_peer
            .runtime
            .block_on(
                pull_peer
                    .client
                    .refresh_document_diagnostics(&uri, Duration::ZERO)
            )
            .is_err()
    );
    assert!(
        !pull_peer
            .frames()
            .iter()
            .any(|frame| frame["method"] == "textDocument/diagnostic")
    );
}

#[test]
fn pull_timeouts_cancel_the_request_without_automatic_replay() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = peer(temp.path()) else {
        return;
    };
    let (_, uri) = source(&peer, temp.path(), "source");
    peer.configure(json!({"textDocument/diagnostic":[{"hold":true}]}));
    let error = peer
        .runtime
        .block_on(
            peer.client
                .refresh_document_diagnostics(&uri, Duration::from_millis(30)),
        )
        .unwrap_err();
    assert!(error.to_string().contains("LSP_TIMEOUT"), "{error}");
    assert!(!peer.client.diagnostics_snapshot().contains_key(&uri));
    let frames = peer.frames();
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["method"] == "textDocument/diagnostic")
            .count(),
        1
    );
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["method"] == "$/cancelRequest")
            .count(),
        1
    );
}

#[test]
fn unadvertised_related_documents_are_not_imported_as_requested_results() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = peer(temp.path()) else {
        return;
    };
    let (_, uri) = source(&peer, temp.path(), "source");
    peer.configure(json!({"textDocument/diagnostic":[{"result":{
        "kind":"full","items":[diagnostic("requested")],
        "relatedDocuments":{"file:///unrequested.rs":{"kind":"full","items":[diagnostic("unrequested")]}}
    }}]}));
    refresh(&peer, &uri).unwrap();
    let snapshot = peer.client.diagnostics_snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[&uri][0]["message"], "requested");
}

#[test]
fn checked_cache_read_distinguishes_missing_and_explicit_empty_reports() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = Fixture::connect(temp.path(), json!({"textDocumentSync":1})) else {
        return;
    };
    let (_, uri) = source(&peer, temp.path(), "source");
    let error = peer
        .runtime
        .block_on(peer.client.document_diagnostics(&uri, Duration::ZERO))
        .unwrap_err();
    assert!(error.to_string().contains("LSP_DIAGNOSTICS_PENDING"));
    peer.client
        .accept_diagnostics(&json!({"uri":uri,"diagnostics":[]}));
    assert!(
        peer.runtime
            .block_on(peer.client.document_diagnostics(&uri, Duration::ZERO))
            .unwrap()
            .is_empty()
    );
    peer.client.kill();
    let error = peer
        .runtime
        .block_on(peer.client.document_diagnostics(&uri, Duration::ZERO))
        .unwrap_err();
    assert!(error.to_string().contains("LSP_TRANSPORT_CLOSED"));
}

#[test]
fn checked_pull_preserves_original_failure_even_with_a_previous_cached_report() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = peer(temp.path()) else {
        return;
    };
    let (_, uri) = source(&peer, temp.path(), "source");
    peer.configure(json!({"textDocument/diagnostic":[
        {"result":{"kind":"full","resultId":"prior","items":[diagnostic("prior")]}},
        {"error":{"code":-32603,"message":"refresh failed"}}
    ]}));
    let items = peer
        .runtime
        .block_on(
            peer.client
                .document_diagnostics(&uri, Duration::from_secs(5)),
        )
        .unwrap();
    assert_eq!(items[0]["message"], "prior");
    let error = peer
        .runtime
        .block_on(
            peer.client
                .document_diagnostics(&uri, Duration::from_secs(5)),
        )
        .unwrap_err();
    assert!(error.to_string().contains("refresh failed"));
    assert_eq!(
        peer.client.diagnostics_snapshot()[&uri][0]["message"],
        "prior"
    );
}

#[test]
fn checked_diagnostics_rejects_changed_document_while_waiting_for_a_push() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = Fixture::connect(temp.path(), json!({"textDocumentSync":1})) else {
        return;
    };
    let (path, uri) = source(&peer, temp.path(), "before");
    peer.runtime.block_on(async {
        let mut pending = Box::pin(
            peer.client
                .document_diagnostics(&uri, Duration::from_secs(5)),
        );
        assert!(futures::poll!(pending.as_mut()).is_pending());
        std::fs::write(&path, "after").unwrap();
        peer.client.ensure_synced(&path, "rust").unwrap();
        peer.client
            .accept_diagnostics(&json!({"uri":uri,"diagnostics":[diagnostic("new revision")]}));
        let error = pending.await.unwrap_err();
        assert!(error.to_string().contains("changed or closed"));
    });
}

#[test]
fn checked_cache_read_cannot_return_success_after_owner_cancellation() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = peer(temp.path()) else {
        return;
    };
    let (_, uri) = source(&peer, temp.path(), "source");
    peer.client
        .accept_diagnostics(&json!({"uri":uri,"diagnostics":[]}));
    let owner = peer
        .runtime
        .request_cx_with_budget(asupersync::Budget::new());
    owner.cancel_with(
        asupersync::types::CancelKind::User,
        Some("cancel diagnostic query"),
    );
    let _guard = owner.set_current_restricted();
    let error = futures::executor::block_on(peer.client.document_diagnostics(&uri, Duration::ZERO))
        .unwrap_err();
    assert!(error.to_string().contains("LSP_CANCELLED"));
}

#[test]
fn unversioned_baselines_cannot_reuse_result_ids_or_accept_close_reopen_races() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = Fixture::connect(
        temp.path(),
        json!({
            "textDocumentSync":0,
            "diagnosticProvider":{"interFileDependencies":false,"workspaceDiagnostics":false}
        }),
    ) else {
        return;
    };
    let (path, uri) = source(&peer, temp.path(), "same contents");
    peer.configure(json!({"textDocument/diagnostic":[
        {"result":{"kind":"full","resultId":"first","items":[]}},
        {"result":{"kind":"full","resultId":"second","items":[]}},
        {"hold":true}
    ]}));
    refresh(&peer, &uri).unwrap();
    refresh(&peer, &uri).unwrap();
    for frame in peer
        .frames()
        .iter()
        .filter(|frame| frame["method"] == "textDocument/diagnostic")
    {
        assert!(frame["params"].get("previousResultId").is_none());
    }
    peer.runtime.block_on(async {
        let mut pending = Box::pin(
            peer.client
                .refresh_document_diagnostics(&uri, Duration::from_secs(5)),
        );
        assert!(futures::poll!(pending.as_mut()).is_pending());
        peer.client.invalidate(&uri);
        peer.client.ensure_synced(&path, "rust").unwrap();
        peer.client
            .call_no_wait_notify(
                "test/release",
                json!({"result":{
                    "kind":"full","items":[diagnostic("retired incarnation")]
                }}),
            )
            .unwrap();
        assert!(
            pending
                .await
                .unwrap_err()
                .to_string()
                .contains("changed or closed")
        );
    });
    assert!(!peer.client.diagnostics_snapshot().contains_key(&uri));
}

#[test]
fn document_diagnostics_retries_after_concurrent_push_within_budget() {
    let temp = tempfile::tempdir().unwrap();
    let Some(peer) = peer(temp.path()) else {
        return;
    };
    let (_, uri) = source(&peer, temp.path(), "pub fn broken() {\n");
    let push_error = diagnostic("concurrent server push");
    let fresh_report = diagnostic("revalidated syntax diagnostic");
    peer.configure(json!({"textDocument/diagnostic":[
        {"hold":true},
        {"result":{"kind":"full","resultId":"fresh","items":[fresh_report]}}
    ]}));
    let items = peer
        .runtime
        .block_on(async {
            let mut pending = Box::pin(
                peer.client
                    .document_diagnostics(&uri, Duration::from_secs(5)),
            );
            assert!(futures::poll!(pending.as_mut()).is_pending());
            peer.client
                .call_no_wait_notify(
                    "test/release",
                    json!({"result":{"kind":"full","resultId":"stale","items":[]}}),
                )
                .expect("release buffered pull response");
            let push = json!({
                "jsonrpc":"2.0",
                "method":"textDocument/publishDiagnostics",
                "params":{"uri":uri,"diagnostics":[push_error]}
            });
            let (id, response) = peer
                .client
                .rpc
                .request("test/notifications", json!({"notifications":[push]}))
                .expect("push notification request");
            crate::lsp::jsonrpc::await_completion(response, Duration::from_secs(5), || {
                peer.client.rpc.cancel_request(id);
            })
            .await
            .expect("push acknowledgement")
            .expect("push succeeded");
            pending.await
        })
        .expect("document_diagnostics must revalidate after concurrent push");
    assert_eq!(items, vec![fresh_report]);
}
