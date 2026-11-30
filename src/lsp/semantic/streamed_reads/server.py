"""Framed-stdio peer for production streamed semantic-read tests.

Only the wire peer is scripted. Tests exercise Pi's real tool, client, transport,
partial-result owner, semantic validators and output rendering.
"""
import copy
import json
import pathlib
import sys

mode, root_arg = sys.argv[1:3]
root = pathlib.Path(root_arg)
frames_path = root / "streamed-read-frames.jsonl"
calls = {}
old_tokens = {}
documents = {}
versions = {}
anchor_report = None
analysis_mode = mode.startswith("analysis-")


def send(value):
    body = json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    sys.stdout.buffer.write(("Content-Length: %d\r\n\r\n" % len(body)).encode("ascii"))
    sys.stdout.buffer.write(body)
    sys.stdout.buffer.flush()


def reply(message, result):
    send({"jsonrpc": "2.0", "id": message["id"], "result": result})


def error(message, code, text):
    send({"jsonrpc": "2.0", "id": message["id"], "error": {"code": code, "message": text}})


def progress(token, value):
    send({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": token, "value": value}})


def span(start, end):
    return {"start": {"line": 0, "character": start}, "end": {"line": 0, "character": end}}


def dependency_name():
    dependency_uri = (root.resolve() / "dependency.pistream").as_uri()
    return documents.get(dependency_uri, "not-open").strip()


def diagnostic_items():
    return [{"range": span(0, 1), "message": dependency_name(), "severity": 1}]


def publish_after_update(uri):
    global anchor_report
    if mode != "analysis-push":
        return
    anchor_uri = (root.resolve() / "anchor.pistream").as_uri()
    if uri != anchor_uri:
        # A queued job for the old dependency context can keep the same
        # anchor version. It must not refill the newly invalidated cache.
        if anchor_report is not None:
            send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                  "params": anchor_report})
        return
    if uri not in versions:
        return
    previous = anchor_report
    anchor_report = {"uri": uri, "version": versions[uri],
                     "diagnostics": diagnostic_items()}
    send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
          "params": anchor_report})
    if previous is not None:
        # Deliver the old report AFTER the fresh one too. A cache-only fix
        # without a new target revision would allow this stale overwrite.
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": previous})


def hierarchy_item(name, uri):
    return {"name": name, "kind": 12, "uri": uri,
            "range": span(0, 14), "selectionRange": span(3, 9),
            "data": {"dependency": name, "opaque": [True, None, "$(not executed)"]}}


def values(method):
    first_uri = (root.resolve() / "metadata-target.rs").as_uri()
    second_uri = "untitled:virtual-target"
    if method == "workspace/symbol":
        return [
            {"name": "alpha", "kind": 12, "location": {"uri": first_uri, "range": span(0, 1)}},
            {"name": "界", "kind": 12, "location": {"uri": second_uri},
             "data": {"ticket": 7, "nested": [True, None, "$(not executed)"]}},
        ]
    if method == "textDocument/references" or mode == "single":
        return [{"uri": first_uri, "range": span(0, 1)},
                {"uri": second_uri, "range": span(1, 2)}]
    return [
        {"targetUri": uri, "targetRange": span(0, 7),
         "targetSelectionRange": span(1, 3), "originSelectionRange": span(0, 2)}
        for uri in [first_uri, second_uri]
    ]


while True:
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            sys.exit(0)
        if line in (b"\r\n", b"\n"):
            break
        key, value = line.decode("ascii").split(":", 1)
        headers[key.lower()] = value.strip()
    message = json.loads(sys.stdin.buffer.read(int(headers["content-length"])))
    with frames_path.open("a", encoding="utf-8") as log:
        log.write(json.dumps(message, ensure_ascii=False) + "\n")
    method = message.get("method")
    params = message.get("params") or {}
    if method == "exit":
        break
    if method == "initialized":
        if mode != "warmup":
            send({"jsonrpc": "2.0", "method": "experimental/serverStatus",
                  "params": {"quiescent": True}})
        continue
    if method == "textDocument/didOpen":
        document = params["textDocument"]
        documents[document["uri"]] = document["text"]
        versions[document["uri"]] = document["version"]
        publish_after_update(document["uri"])
        continue
    if method == "textDocument/didChange":
        # This peer negotiates full synchronization. Never read changed files
        # itself: cross-file results below must depend on actual wire updates.
        document = params["textDocument"]
        documents[document["uri"]] = params["contentChanges"][0]["text"]
        versions[document["uri"]] = document["version"]
        publish_after_update(document["uri"])
        continue
    if method == "textDocument/didClose":
        uri = params["textDocument"]["uri"]
        documents.pop(uri, None)
        versions.pop(uri, None)
        publish_after_update(uri)
        continue
    if "id" not in message:
        continue
    if method == "initialize":
        capabilities = {
            "textDocumentSync": 1, "positionEncoding": "utf-16",
            "workspaceSymbolProvider": {"resolveProvider": True},
            "referencesProvider": True, "definitionProvider": True,
            "typeDefinitionProvider": True, "implementationProvider": True,
            "hoverProvider": True,
        }
        if mode == "peer-sync" or analysis_mode:
            capabilities["completionProvider"] = {"resolveProvider": False}
        if analysis_mode:
            capabilities["codeActionProvider"] = True
            capabilities["callHierarchyProvider"] = True
            capabilities["typeHierarchyProvider"] = True
            if mode == "analysis-pull":
                capabilities["diagnosticProvider"] = {
                    "identifier": "dependent-analysis", "interFileDependencies": True,
                    "workspaceDiagnostics": True,
                }
        reply(message, {"capabilities": capabilities})
        continue
    if method == "shutdown":
        reply(message, None)
        continue
    if mode == "peer-sync" or analysis_mode:
        dependency = dependency_name()
        if method == "textDocument/diagnostic":
            result_id = "peer:" + dependency
            if params.get("previousResultId") == result_id:
                reply(message, {"kind": "unchanged", "resultId": result_id})
            else:
                reply(message, {"kind": "full", "resultId": result_id,
                                "items": diagnostic_items()})
            continue
        if method == "workspace/diagnostic":
            anchor_uri = (root.resolve() / "anchor.pistream").as_uri()
            reply(message, {"items": [{
                "uri": anchor_uri, "version": versions.get(anchor_uri),
                "kind": "full", "resultId": "peer:" + dependency,
                "items": diagnostic_items(),
            }]})
            continue
        if method == "textDocument/codeAction":
            context = params["context"]["diagnostics"]
            if mode == "analysis-pull" and not context:
                error(message, -32602, "pull quick fixes require their fresh diagnostic")
            elif any(item["message"] != dependency for item in context):
                error(message, -32602, "quick fix received obsolete diagnostic context")
            else:
                reply(message, [{"title": dependency, "kind": "quickfix", "edit": {
                    "changes": {params["textDocument"]["uri"]: [{
                        "range": span(3, 9), "newText": "fixed",
                    }]},
                }}])
            continue
        if method in ("textDocument/prepareCallHierarchy", "textDocument/prepareTypeHierarchy"):
            reply(message, [hierarchy_item(dependency, params["textDocument"]["uri"])])
            continue
        if method in ("callHierarchy/incomingCalls", "callHierarchy/outgoingCalls",
                      "typeHierarchy/supertypes", "typeHierarchy/subtypes"):
            # Traversal must retain the exact prepare result, including data.
            name = params["item"]["data"]["dependency"]
            related = hierarchy_item(name, "untitled:" + name)
            if method == "callHierarchy/incomingCalls":
                reply(message, [{"from": related, "fromRanges": [span(3, 9)]}])
            elif method == "callHierarchy/outgoingCalls":
                reply(message, [{"to": related, "fromRanges": [span(3, 9)]}])
            else:
                reply(message, [related])
            continue
        if method == "textDocument/hover":
            reply(message, {"contents": {"kind": "plaintext", "value": dependency}})
            continue
        if method == "textDocument/completion":
            reply(message, [{"label": dependency, "textEdit": {
                "range": span(3, 3), "newText": dependency,
            }}])
            continue
        if method in ("textDocument/definition", "textDocument/references",
                      "textDocument/typeDefinition", "textDocument/implementation"):
            reply(message, [{"uri": "untitled:" + dependency, "range": span(0, 1)}])
            continue
        if method == "workspace/symbol":
            reply(message, [{"name": dependency, "kind": 12, "location": {
                "uri": "untitled:" + dependency, "range": span(0, 1),
            }}])
            continue
    if method == "textDocument/hover":
        if "partialResultToken" in params:
            error(message, -32602, "hover must not negotiate array fragments")
        else:
            reply(message, {"contents": {"kind": "plaintext", "value": "still usable"}})
        continue
    if method == "workspaceSymbol/resolve":
        result = copy.deepcopy(params)
        result["location"]["range"] = span(2, 4)
        reply(message, result)
        continue
    if method not in ("workspace/symbol", "textDocument/references", "textDocument/definition",
                      "textDocument/typeDefinition", "textDocument/implementation"):
        error(message, -32601, "unexpected request")
        continue
    token = params.get("partialResultToken")
    if not isinstance(token, str) or not token:
        error(message, -32602, "expected a partial-result token")
        continue
    calls[method] = calls.get(method, 0) + 1
    attempt = calls[method]
    batch = values(method)
    if mode == "legacy":
        reply(message, batch)
        continue
    if mode == "single":
        reply(message, batch[0])
        continue
    if mode == "legacy-null":
        reply(message, None)
        continue
    if mode == "warmup" and attempt == 1:
        progress(token, [])
        reply(message, None)
        continue
    if mode == "retry" and attempt == 1:
        old_tokens[method] = token
        progress(token, [{"uri": "untitled:discarded-attempt", "range": span(0, 1)}])
        error(message, -32801, "index changed")
        continue
    if mode == "retry":
        progress(old_tokens[method], [{"uri": "untitled:late-old-attempt", "range": span(0, 1)}])
    # Foreign and work-done progress must not be interpreted as an array part.
    progress("foreign-work-done", {"kind": "report", "percentage": 70})
    if mode == "too-many":
        progress(token, [batch[0]] * 2048)
        progress(token, [batch[0]] * 2049)
        reply(message, None)
        continue
    if mode == "oversized":
        large = copy.deepcopy(batch[0])
        large["extra"] = "x" * (2 * 1024 * 1024)
        progress(token, [large])
        reply(message, None)
        continue
    progress(token, [batch[0]])
    if mode == "stall":
        continue
    if mode == "error":
        error(message, -32603, "search failed after progress")
        continue
    if mode == "malformed-fragment":
        progress(token, {"items": [batch[1]]})
        reply(message, None)
        continue
    if mode == "nonempty-terminal":
        reply(message, [batch[1]])
        continue
    if mode == "bad-tail":
        if method == "workspace/symbol":
            batch[1]["kind"] = 0
        elif method == "textDocument/references":
            batch[1]["range"] = span(7, 2)
        else:
            batch[1]["targetSelectionRange"] = span(1, 20)
    progress(token, [])
    progress(token, [batch[1]])
    if mode == "source-change":
        (root / "anchor.pistream").write_text("fn changed() {}\n", encoding="utf-8")
    reply(message, [] if mode == "terminal-empty" else None)
