//! End-to-end tests of the `kara-lsp` server loop over an in-memory
//! connection (`lsp_server::Connection::memory`) — no real process / stdio.
//! Drives the full protocol the way an editor would: initialize handshake →
//! open/change documents → assert on the published diagnostics → shutdown.
//! Pins both the diagnostics wiring and the clean-shutdown path (the loop must
//! not deadlock on `shutdown` — the reason `serve` takes the connection by
//! value).

use std::thread;
use std::time::Duration;

use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use serde_json::json;

/// Send a request from the client end.
fn req(client: &Connection, id: i32, method: &str, params: serde_json::Value) {
    client
        .sender
        .send(Message::Request(Request {
            id: RequestId::from(id),
            method: method.to_string(),
            params,
        }))
        .unwrap();
}

/// Send a notification from the client end.
fn notify(client: &Connection, method: &str, params: serde_json::Value) {
    client
        .sender
        .send(Message::Notification(Notification {
            method: method.to_string(),
            params,
        }))
        .unwrap();
}

/// Block for the next message on the client end (with a timeout so a hang
/// fails the test instead of wedging CI).
fn recv(client: &Connection) -> Message {
    client
        .receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("timed out waiting for a server message")
}

/// Read messages until a `textDocument/publishDiagnostics` arrives; return its
/// `diagnostics` array. Skips any interleaved server messages.
fn next_diagnostics(client: &Connection) -> Vec<serde_json::Value> {
    loop {
        match recv(client) {
            Message::Notification(n) if n.method == "textDocument/publishDiagnostics" => {
                return n.params["diagnostics"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
            }
            _ => continue,
        }
    }
}

fn did_open(client: &Connection, uri: &str, text: &str) {
    notify(
        client,
        "textDocument/didOpen",
        json!({"textDocument":{"uri":uri,"languageId":"kara","version":1,"text":text}}),
    );
}

fn did_change_full(client: &Connection, uri: &str, version: i32, text: &str) {
    notify(
        client,
        "textDocument/didChange",
        json!({"textDocument":{"uri":uri,"version":version},"contentChanges":[{"text":text}]}),
    );
}

#[test]
fn server_publishes_diagnostics_and_shuts_down_cleanly() {
    let (server, client) = Connection::memory();
    let server_thread = thread::spawn(move || kara_lsp::serve(server));

    // 1. initialize handshake.
    req(
        &client,
        1,
        "initialize",
        json!({"capabilities":{}, "processId":null}),
    );
    let init = recv(&client);
    let Message::Response(Response {
        result: Some(caps), ..
    }) = init
    else {
        panic!("expected initialize response, got {init:?}");
    };
    // Incremental: range edits (B-2026-11-21-33).
    assert_eq!(caps["capabilities"]["textDocumentSync"], json!(2));
    notify(&client, "initialized", json!({}));

    // 2. open a document with a type error → one diagnostic on line 0.
    let uri = "file:///t.kara";
    did_open(&client, uri, "fn main() { let x: i32 = \"nope\"; }");
    let diags = next_diagnostics(&client);
    assert_eq!(diags.len(), 1, "expected one diagnostic, got {diags:?}");
    assert_eq!(diags[0]["code"], json!("E0200"));
    assert_eq!(diags[0]["source"], json!("kara"));
    assert_eq!(diags[0]["severity"], json!(1)); // ERROR
    assert_eq!(diags[0]["range"]["start"]["line"], json!(0));
    assert!(
        diags[0]["range"]["end"]["character"].as_u64().unwrap()
            > diags[0]["range"]["start"]["character"].as_u64().unwrap(),
        "range must be non-empty: {:?}",
        diags[0]["range"]
    );

    // 3. edit to a clean buffer → diagnostics clear to empty.
    did_change_full(&client, uri, 2, "fn f(a: i64) -> i64 { a }");
    assert!(
        next_diagnostics(&client).is_empty(),
        "clean buffer must clear diagnostics"
    );

    // 4. hover over the `a` in the body (line 0, char 22) → `i64`.
    req(
        &client,
        3,
        "textDocument/hover",
        json!({"textDocument":{"uri":uri},"position":{"line":0,"character":22}}),
    );
    let hv = recv(&client);
    let Message::Response(Response {
        result: Some(hover),
        ..
    }) = hv
    else {
        panic!("expected hover response, got {hv:?}");
    };
    assert_eq!(hover["contents"]["kind"], json!("markdown"));
    assert_eq!(hover["contents"]["value"], json!("```kara\ni64\n```"));

    // 5. hover where nothing typed sits (the `fn` keyword) → null result.
    req(
        &client,
        4,
        "textDocument/hover",
        json!({"textDocument":{"uri":uri},"position":{"line":0,"character":0}}),
    );
    let hv2 = recv(&client);
    assert!(
        matches!(&hv2, Message::Response(Response { result, error, .. })
            if result.as_ref().map(|v| v.is_null()).unwrap_or(true) && error.is_none()),
        "expected null hover result, got {hv2:?}"
    );

    // 6. shutdown / exit → the server thread returns Ok and the loop does not
    //    hang.
    req(&client, 2, "shutdown", serde_json::Value::Null);
    let sd = recv(&client);
    assert!(
        matches!(sd, Message::Response(Response { ref id, .. }) if *id == RequestId::from(2)),
        "expected shutdown response, got {sd:?}"
    );
    notify(&client, "exit", serde_json::Value::Null);
    drop(client); // reader EOF, as a real editor closing the pipe

    let joined = server_thread.join().expect("server thread panicked");
    assert!(joined.is_ok(), "serve returned an error: {joined:?}");
}

#[test]
fn server_clears_diagnostics_on_close() {
    let (server, client) = Connection::memory();
    let server_thread = thread::spawn(move || kara_lsp::serve(server));

    req(&client, 1, "initialize", json!({"capabilities":{}}));
    recv(&client);
    notify(&client, "initialized", json!({}));

    let uri = "file:///c.kara";
    did_open(&client, uri, "fn main() { let _ = undefined_name(); }");
    assert!(!next_diagnostics(&client).is_empty());

    // didClose must publish an empty diagnostic set to wipe the squiggles.
    notify(
        &client,
        "textDocument/didClose",
        json!({"textDocument":{"uri":uri}}),
    );
    assert!(next_diagnostics(&client).is_empty());

    req(&client, 2, "shutdown", serde_json::Value::Null);
    recv(&client);
    notify(&client, "exit", serde_json::Value::Null);
    drop(client);
    assert!(server_thread.join().unwrap().is_ok());
}

#[test]
fn server_answers_definition_and_document_symbols() {
    let (server, client) = Connection::memory();
    let server_thread = thread::spawn(move || kara_lsp::serve(server));

    req(&client, 1, "initialize", json!({"capabilities":{}}));
    let init = recv(&client);
    let Message::Response(Response {
        result: Some(caps), ..
    }) = init
    else {
        panic!("expected initialize response, got {init:?}");
    };
    assert_eq!(caps["capabilities"]["definitionProvider"], json!(true));
    assert_eq!(caps["capabilities"]["documentSymbolProvider"], json!(true));
    notify(&client, "initialized", json!({}));

    let uri = "file:///d.kara";
    let src = "fn helper() -> i64 { 1 }\nfn main() -> i64 { helper() }";
    did_open(&client, uri, src);
    next_diagnostics(&client); // consume the (empty) diagnostics publish

    // go-to-definition on the `helper` call (line 1, char 19) → the `helper`
    // definition, which starts at line 0.
    req(
        &client,
        2,
        "textDocument/definition",
        json!({"textDocument":{"uri":uri},"position":{"line":1,"character":19}}),
    );
    let d = recv(&client);
    let Message::Response(Response {
        result: Some(loc), ..
    }) = d
    else {
        panic!("expected definition response, got {d:?}");
    };
    assert_eq!(loc["uri"], json!(uri));
    assert_eq!(loc["range"]["start"], json!({"line":0,"character":0}));

    // find-references on the `helper` call → all use-sites (one call here).
    req(
        &client,
        5,
        "textDocument/references",
        json!({"textDocument":{"uri":uri},"position":{"line":1,"character":19},"context":{"includeDeclaration":false}}),
    );
    let rf = recv(&client);
    let Message::Response(Response {
        result: Some(refs), ..
    }) = rf
    else {
        panic!("expected references response, got {rf:?}");
    };
    let refs = refs.as_array().expect("references returns an array");
    assert_eq!(refs.len(), 1, "one call site: {refs:?}");
    assert_eq!(refs[0]["range"]["start"], json!({"line":1,"character":19}));

    // document outline → both top-level functions, in order, kind FUNCTION (12).
    req(
        &client,
        3,
        "textDocument/documentSymbol",
        json!({"textDocument":{"uri":uri}}),
    );
    let ds = recv(&client);
    let Message::Response(Response {
        result: Some(syms), ..
    }) = ds
    else {
        panic!("expected documentSymbol response, got {ds:?}");
    };
    let arr = syms.as_array().expect("documentSymbol returns an array");
    let names: Vec<&str> = arr.iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["helper", "main"]);
    assert!(
        arr.iter().all(|s| s["kind"] == json!(12)),
        "all should be FUNCTION (kind 12): {arr:?}"
    );

    req(&client, 4, "shutdown", serde_json::Value::Null);
    recv(&client);
    notify(&client, "exit", serde_json::Value::Null);
    drop(client);
    assert!(server_thread.join().unwrap().is_ok());
}

#[test]
fn server_formats_a_document() {
    let (server, client) = Connection::memory();
    let server_thread = thread::spawn(move || kara_lsp::serve(server));

    req(&client, 1, "initialize", json!({"capabilities":{}}));
    let init = recv(&client);
    let Message::Response(Response {
        result: Some(caps), ..
    }) = init
    else {
        panic!("expected initialize response, got {init:?}");
    };
    assert_eq!(
        caps["capabilities"]["documentFormattingProvider"],
        json!(true)
    );
    notify(&client, "initialized", json!({}));

    let uri = "file:///f.kara";
    did_open(&client, uri, "fn   main( ){let x=1+2;}");
    next_diagnostics(&client);

    req(
        &client,
        2,
        "textDocument/formatting",
        json!({"textDocument":{"uri":uri},"options":{"tabSize":4,"insertSpaces":true}}),
    );
    let fmt = recv(&client);
    let Message::Response(Response {
        result: Some(edits),
        ..
    }) = fmt
    else {
        panic!("expected formatting response, got {fmt:?}");
    };
    let arr = edits.as_array().expect("formatting returns an edit array");
    assert_eq!(arr.len(), 1, "one full-document replace: {arr:?}");
    assert_eq!(arr[0]["range"]["start"], json!({"line":0,"character":0}));
    let new_text = arr[0]["newText"].as_str().unwrap();
    assert!(new_text.contains("fn main"), "reformatted: {new_text:?}");
    assert_ne!(new_text, "fn   main( ){let x=1+2;}");

    req(&client, 3, "shutdown", serde_json::Value::Null);
    recv(&client);
    notify(&client, "exit", serde_json::Value::Null);
    drop(client);
    assert!(server_thread.join().unwrap().is_ok());
}

/// The quick-fix path over the real protocol: capability advertised at
/// `initialize`, request dispatched, and a workspace edit that carries the
/// compiler's own machine-applicable replacement.
///
/// The unit tests in `analysis` cover the edit computation. This covers the
/// WIRING — a wrong method constant or params shape would leave
/// `analysis::code_actions` perfectly correct and never called, which is
/// exactly the failure the missing handler was.
#[test]
fn server_offers_quick_fixes_over_the_protocol() {
    let (server, client) = Connection::memory();
    let server_thread = thread::spawn(move || kara_lsp::serve(server));

    req(
        &client,
        1,
        "initialize",
        json!({"capabilities":{}, "processId":null}),
    );
    let init = recv(&client);
    let Message::Response(Response {
        result: Some(caps), ..
    }) = init
    else {
        panic!("expected initialize response, got {init:?}");
    };
    // Advertised as OPTIONS naming the kind, not a bare `true`: a client that
    // pre-filters by kind (or drives "fix all") needs the kind up front.
    // `refactor.rewrite` is the `.unwrap()` -> `.expect` rewrite on an
    // ordinary Option, which carries no diagnostic (B-2026-11-05-3).
    // `source.fixAll` is the whole file as `karac fix` leaves it
    // (B-2026-12-03-97).
    assert_eq!(
        caps["capabilities"]["codeActionProvider"]["codeActionKinds"],
        json!(["quickfix", "refactor.rewrite", "source.fixAll"]),
        "codeActionProvider not advertised: {:?}",
        caps["capabilities"]["codeActionProvider"]
    );
    notify(&client, "initialized", json!({}));

    // A resolver typo — `karac fix` renders this exact fix as
    // `` `cout` → `count` `` from the CLI.
    let uri = "file:///fix.kara";
    let text = "fn main() {\n    let count: i64 = 1;\n    println(cout);\n}\n";
    did_open(&client, uri, text);
    let diags = next_diagnostics(&client);
    assert_eq!(diags.len(), 1, "expected one diagnostic, got {diags:?}");

    req(
        &client,
        2,
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": diags[0]["range"],
            "context": {"diagnostics": [diags[0]]}
        }),
    );
    let resp = loop {
        match recv(&client) {
            Message::Response(r) if r.id == RequestId::from(2) => break r,
            _ => continue,
        }
    };
    let actions = resp.result.expect("codeAction returned no result");
    let actions = actions.as_array().expect("expected an array of actions");
    assert_eq!(actions.len(), 1, "expected one quick fix: {actions:?}");
    assert_eq!(actions[0]["title"], json!("Replace `cout` with `count`"));
    assert_eq!(actions[0]["kind"], json!("quickfix"));
    let edits = &actions[0]["edit"]["changes"][uri];
    assert_eq!(edits[0]["newText"], json!("count"));
    assert_eq!(edits[0]["range"]["start"]["line"], json!(2));
    assert_eq!(edits[0]["range"]["start"]["character"], json!(12));

    req(&client, 99, "shutdown", json!(null));
    loop {
        match recv(&client) {
            Message::Response(r) if r.id == RequestId::from(99) => break,
            _ => continue,
        }
    }
    notify(&client, "exit", json!(null));
    server_thread.join().unwrap().unwrap();
}
