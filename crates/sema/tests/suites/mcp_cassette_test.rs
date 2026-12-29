//! Acceptance gate for MCP-call cassette record/replay (M5). A stdio server
//! whose `count` tool returns an ever-incrementing `call-N` is the oracle: after
//! recording one call (`call-1`), a **replay** must return `call-1` again — if it
//! had actually hit the server the counter would have advanced to `call-2`. A
//! final cassette-free call proves the server *would* have returned `call-2`, so
//! the replayed value provably came from the tape, not the network.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::common::sema_path;
use sema::{Interpreter, InterpreterBuilder};
use sema_core::{Caps, Sandbox, Value};
use sema_llm::builtins::{install_cassette, take_cassette};
use sema_llm::cassette::{Cassette, CassetteMode};
use sema_mcp::builtins::{connect_from_config, ConnectOpts};

const SERVER: &str = r#"
import json, sys
initialized = False
counter = 0
def send(m):
    sys.stdout.write(json.dumps(m) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    r = json.loads(line); method = r.get("method"); rid = r.get("id")
    if rid is None:
        if method == "notifications/initialized":
            initialized = True
        continue
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "serverInfo": {"name": "counter", "version": "1"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": rid, "result": {"tools": [
            {"name": "count", "description": "increment",
             "inputSchema": {"type": "object", "properties": {}}}]}})
    elif method == "tools/call":
        counter += 1
        send({"jsonrpc": "2.0", "id": rid, "result": {
            "content": [{"type": "text", "text": "call-%d" % counter}], "isError": False}})
    else:
        send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "no"}})
"#;

fn connect_expr() -> String {
    let encoded = serde_json::to_string(SERVER).unwrap();
    format!(r#"(define server (mcp/connect {{:command "python3" :args ["-c" {encoded}]}}))"#)
}

fn tape_path() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "sema-mcp-cassette-{}-{}/tape.ndjson",
        std::process::id(),
        n
    ))
}

#[test]
fn mcp_call_records_then_replays_without_hitting_the_server() {
    let tape = tape_path();

    // `Interpreter::new()` registers the MCP builtins + the cassette hook and
    // resets runtime state — so install the cassette AFTER building it.
    let interp = Interpreter::new();
    interp.eval_str(&connect_expr()).expect("connect");

    // --- Record: the real call runs and is taped. ---
    install_cassette(Cassette::load(tape.clone(), CassetteMode::Record));
    let r1 = interp
        .eval_str(r#"(mcp/call server "count" {})"#)
        .expect("record call");
    assert_eq!(r1.as_str(), Some("call-1"));
    take_cassette()
        .expect("cassette installed")
        .save()
        .expect("save tape");

    // --- Replay: the server is still alive, but the call must be served from
    //     the tape (so the counter stays at 1). ---
    install_cassette(Cassette::load(tape, CassetteMode::Replay));
    let r2 = interp
        .eval_str(r#"(mcp/call server "count" {})"#)
        .expect("replay call");
    assert_eq!(
        r2.as_str(),
        Some("call-1"),
        "replay must return the recorded value, not re-hit the server"
    );

    // --- Proof: drop the cassette and call for real → the server advances to
    //     call-2, confirming the replay above did NOT touch it. ---
    take_cassette();
    let r3 = interp
        .eval_str(r#"(mcp/call server "count" {})"#)
        .expect("live call");
    assert_eq!(r3.as_str(), Some("call-2"));

    interp.eval_str("(mcp/close server)").ok();
}

#[test]
fn cassette_replay_miss_errors_on_argument_drift() {
    let tape = tape_path();
    let interp = Interpreter::new();
    interp.eval_str(&connect_expr()).expect("connect");

    // Record a call with specific arguments.
    install_cassette(Cassette::load(tape.clone(), CassetteMode::Record));
    interp
        .eval_str(r#"(mcp/call server "count" {:x 1})"#)
        .expect("record");
    take_cassette().unwrap().save().unwrap();

    // Replay a call whose arguments drifted → no matching tape entry → a hard
    // replay-miss error (rather than silently hitting the network).
    install_cassette(Cassette::load(tape, CassetteMode::Replay));
    let err = interp
        .eval_str(r#"(mcp/call server "count" {:x 2})"#)
        .expect_err("argument drift must be a replay miss");
    assert!(format!("{err}").contains("replay miss"), "got: {err}");
    take_cassette();
    interp.eval_str("(mcp/close server)").ok();
}

const HTTP_AUTH_SERVER: &str = r#"
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer

VALID_AUTH = "Bearer secret-live-token-xyz"
counter = 0

class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _json(self, code, obj, extra_headers=None):
        data = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        for k, v in (extra_headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def do_DELETE(self):
        self.send_response(200)
        self.end_headers()

    def do_POST(self):
        global counter
        if self.headers.get("Authorization", "") != VALID_AUTH:
            self._json(401, {"error": "unauthorized"},
                       {"WWW-Authenticate": 'Bearer error="invalid_token"'})
            return
        length = int(self.headers.get("Content-Length", "0"))
        req = json.loads(self.rfile.read(length))
        method = req.get("method")
        rid = req.get("id")
        if rid is None:
            self.send_response(202)
            self.end_headers()
            return
        if method == "initialize":
            self._json(200, {
                "jsonrpc": "2.0", "id": rid,
                "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "serverInfo": {"name": "http-auth-test", "version": "1.0"}
                }}, {"Mcp-Session-Id": "sess-1"})
        elif method == "tools/list":
            self._json(200, {
                "jsonrpc": "2.0", "id": rid,
                "result": {"tools": [
                    {"name": "echo", "description": "Echo with counter",
                     "inputSchema": {
                         "type": "object",
                         "properties": {
                             "label": {"type": "string"},
                             "fail": {"type": "boolean"}
                         },
                         "required": ["label"]}}
                ]}})
        elif method == "tools/call":
            counter += 1
            args = req.get("params", {}).get("arguments", {})
            label = args.get("label", "")
            is_err = bool(args.get("fail", False))
            self._json(200, {
                "jsonrpc": "2.0", "id": rid,
                "result": {
                    "content": [{"type": "text", "text": "%s#%d" % (label, counter)}],
                    "isError": is_err}})
        else:
            self._json(200, {"jsonrpc": "2.0", "id": rid,
                             "error": {"code": -32601, "message": "no"}})

srv = HTTPServer(("127.0.0.1", 0), H)
print(srv.server_address[1], flush=True)
srv.serve_forever()
"#;

struct HttpServerGuard(Child);

impl Drop for HttpServerGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_http_auth_server() -> (HttpServerGuard, u16) {
    let mut child = Command::new("python3")
        .args(["-u", "-c", HTTP_AUTH_SERVER])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn python3 http mock server");
    let stdout = child.stdout.take().expect("server stdout");
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read bound port");
    let port: u16 = line.trim().parse().expect("valid port");
    (HttpServerGuard(child), port)
}

#[test]
fn http_connect_tools_call_and_close_replay_offline_without_credentials() {
    let (server, port) = start_http_auth_server();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let tape = tape_path();

    // Record against the live authenticated Streamable HTTP server.
    let interp = Interpreter::new();
    let recorded = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :record}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
                   (define tools (mcp/tools s))
                   (define defs (mcp/tools->sema s))
                   (define r1 (mcp/call s "echo" {{:label "a"}}))
                   (define r2 (mcp/call s "echo" {{:label "b"}}))
                   (mcp/close s)
                   (list (length tools) (length defs) r1 r2)))"#,
            tape = sema_path(&tape)
        ))
        .expect("record run should succeed");
    let rec_items = recorded.as_seq().expect("list");
    assert_eq!(rec_items[0].as_int(), Some(1));
    assert_eq!(rec_items[1].as_int(), Some(1));
    assert_eq!(rec_items[2].as_str(), Some("a#1"));
    assert_eq!(rec_items[3].as_str(), Some("b#2"));

    // Verify tape structure and redaction: connect, tools, and calls are present;
    // the bearer token never appears on disk.
    let raw_tape = std::fs::read_to_string(&tape).expect("read tape");
    assert!(
        !raw_tape.contains("secret-live-token-xyz"),
        "bearer token must never be written to the tape"
    );
    let kinds: Vec<String> = raw_tape
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).expect("valid json")["kind"]
                .as_str()
                .expect("kind string")
                .to_string()
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            "mcp-connect",
            "mcp-tools",
            "mcp-tools",
            "mcp-call",
            "mcp-call"
        ]
    );

    // Stop the HTTP server completely so the URL is dead.
    drop(server);

    // Replay with an invalid bearer token and a dead URL.
    let interp_invalid = Interpreter::new();
    let replayed_invalid = interp_invalid
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :replay}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer INVALID"}}}}))
                   (define tools (mcp/tools s))
                   (define defs (mcp/tools->sema s))
                   (define r1 (mcp/call s "echo" {{:label "a"}}))
                   (define r2 (mcp/call s "echo" {{:label "b"}}))
                   (mcp/close s)
                   (list (length tools) (length defs) r1 r2)))"#,
            tape = sema_path(&tape)
        ))
        .expect("replay with invalid token and dead URL must succeed offline");
    assert_eq!(replayed_invalid, recorded);

    // Replay with no :headers at all and a dead URL.
    let interp_no_headers = Interpreter::new();
    let replayed_no_headers = interp_no_headers
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :replay}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"}}))
                   (define tools (mcp/tools s))
                   (define defs (mcp/tools->sema s))
                   (define r1 (mcp/call s "echo" {{:label "a"}}))
                   (define r2 (mcp/call s "echo" {{:label "b"}}))
                   (mcp/close s)
                   (list (length tools) (length defs) r1 r2)))"#,
            tape = sema_path(&tape)
        ))
        .expect("replay without headers and with dead URL must succeed offline");
    assert_eq!(replayed_no_headers, recorded);

    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}

#[test]
fn stdio_connect_tools_and_call_replay_without_spawning_process() {
    let tape = tape_path();
    std::fs::create_dir_all(tape.parent().unwrap()).unwrap();
    let marker = tape.with_extension("spawned");
    let _ = std::fs::remove_file(&marker);

    // Server appends a line to `marker` on every process start so replay can
    // prove no subprocess was spawned.
    let script = format!(
        r#"
import json, sys
with open({marker}, "a") as f:
    f.write("spawned\n")
{body}
"#,
        marker = serde_json::to_string(&marker.to_string_lossy().to_string()).unwrap(),
        body = SERVER
    );
    let encoded = serde_json::to_string(&script).unwrap();

    let interp = Interpreter::new();
    let rec = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :record}}
                 (fn ()
                   (define s (mcp/connect {{:command "python3"
                                            :args ["-c" {encoded}]
                                            :env {{"API_SECRET" "super-secret-env"}}}}))
                   (define tools (mcp/tools s))
                   (define r1 (mcp/call s "count" {{}}))
                   (mcp/close s)
                   (list (length tools) r1)))"#,
            tape = sema_path(&tape)
        ))
        .expect("stdio record");
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().lines().count(),
        1,
        "record run spawns server once"
    );

    // Verify env secret is never written to the tape.
    let raw_tape = std::fs::read_to_string(&tape).expect("read tape");
    assert!(!raw_tape.contains("super-secret-env"));

    // Replay with a different env value: must NOT spawn the subprocess again.
    let interp_replay = Interpreter::new();
    let rep = interp_replay
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :replay}}
                 (fn ()
                   (define s (mcp/connect {{:command "python3"
                                            :args ["-c" {encoded}]
                                            :env {{"API_SECRET" "different"}}}}))
                   (define tools (mcp/tools s))
                   (define r1 (mcp/call s "count" {{}}))
                   (mcp/close s)
                   (list (length tools) r1)))"#,
            tape = sema_path(&tape)
        ))
        .expect("stdio replay offline");
    assert_eq!(rep, rec);
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().lines().count(),
        1,
        "replay must not spawn the stdio MCP server process"
    );

    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}

#[test]
fn replay_miss_on_unrecorded_connect_and_tools_fails_without_network() {
    let tape = tape_path();
    let _ = std::fs::remove_file(&tape);

    // Unrecorded mcp/connect in :replay mode → immediate replay miss, no socket.
    let interp = Interpreter::new();
    let err = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :replay}}
                 (fn () (mcp/connect {{:url "http://127.0.0.1:1/never-recorded"}})))"#,
            tape = sema_path(&tape)
        ))
        .expect_err("unrecorded connect in replay mode must fail");
    assert!(
        err.to_string().contains("replay miss"),
        "expected replay miss, got: {err}"
    );

    // Record connect + call WITHOUT calling mcp/tools.
    let (server, port) = start_http_auth_server();
    let url = format!("http://127.0.0.1:{port}/mcp");
    interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :record}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
                   (mcp/call s "echo" {{:label "only-call"}})
                   (mcp/close s)))"#,
            tape = sema_path(&tape)
        ))
        .expect("record connect + call without tools/list");
    drop(server);

    // Replaying connect + call succeeds without tools/list on tape, while
    // calling mcp/tools fails cleanly with a replay miss.
    let call_ok = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :replay}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"}}))
                   (define out (mcp/call s "echo" {{:label "only-call"}}))
                   (mcp/close s)
                   out))"#,
            tape = sema_path(&tape)
        ))
        .expect("replay connect + call without tools/list must succeed");
    assert_eq!(call_ok.as_str(), Some("only-call#1"));

    let tools_err = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :replay}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"}}))
                   (mcp/tools s)))"#,
            tape = sema_path(&tape)
        ))
        .expect_err("unrecorded tools/list must be a replay miss");
    assert!(
        tools_err.to_string().contains("replay miss"),
        "expected replay miss for mcp/tools, got: {tools_err}"
    );

    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}

#[test]
fn auto_mode_stays_offline_on_hits_and_connects_lazily_on_miss() {
    let tape = tape_path();
    let (server, port) = start_http_auth_server();
    let url = format!("http://127.0.0.1:{port}/mcp");

    let interp = Interpreter::new();
    // 1. Record connect + first call in :auto mode.
    let r1 = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :auto}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
                   (define out (mcp/call s "echo" {{:label "first"}}))
                   (mcp/close s)
                   out))"#,
            tape = sema_path(&tape)
        ))
        .expect("initial :auto record");
    assert_eq!(r1.as_str(), Some("first#1"));

    // 2. Add a second call in :auto mode while server is still live:
    //    connect hits tape (deferred), first call hits tape, second call misses
    //    and lazily connects to record.
    let r2 = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :auto}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
                   (define a (mcp/call s "echo" {{:label "first"}}))
                   (define b (mcp/call s "echo" {{:label "second"}}))
                   (mcp/close s)
                   (list a b)))"#,
            tape = sema_path(&tape)
        ))
        .expect("incremental :auto record via lazy connect");
    let items = r2.as_seq().expect("list");
    assert_eq!(items[0].as_str(), Some("first#1"));
    assert_eq!(items[1].as_str(), Some("second#2"));

    // 3. Stop server: :auto with all calls on tape must now succeed offline.
    drop(server);
    let r3 = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :auto}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"}}))
                   (define a (mcp/call s "echo" {{:label "first"}}))
                   (define b (mcp/call s "echo" {{:label "second"}}))
                   (mcp/close s)
                   (list a b)))"#,
            tape = sema_path(&tape)
        ))
        .expect(":auto with complete tape must stay offline");
    assert_eq!(r3, r2);

    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}

#[test]
fn replay_only_handle_refuses_live_call_after_with_cassette_exits() {
    let tape = tape_path();
    let (server, port) = start_http_auth_server();
    let url = format!("http://127.0.0.1:{port}/mcp");

    let interp = Interpreter::new();
    interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :record}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
                   (mcp/close s)))"#,
            tape = sema_path(&tape)
        ))
        .expect("record connect");

    // Open handle inside :replay block, return it, then attempt a live call outside.
    let err = interp
        .eval_str(&format!(
            r#"(define leaked
                 (llm/with-cassette "{tape}" {{:mode :replay}}
                   (fn () (mcp/connect {{:url "{url}"}}))))
               (mcp/call leaked "echo" {{:label "live"}})"#,
            tape = sema_path(&tape)
        ))
        .expect_err("leaked replay-only handle must not open a live socket");
    assert!(
        err.to_string().contains(":replay mode"),
        "expected :replay mode error, got: {err}"
    );
    // Closing the leaked replay-only handle still succeeds cleanly.
    interp
        .eval_str("(mcp/close leaked)")
        .expect("closing replay-only handle must succeed");

    drop(server);
    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}

#[test]
fn tools_to_sema_handlers_replay_success_and_error_and_respect_allowlist() {
    let tape = tape_path();
    let (server, port) = start_http_auth_server();
    let url = format!("http://127.0.0.1:{port}/mcp");

    let interp = Interpreter::new();
    // Record connect, tools->sema, one succeeding tool call, and one isError=true call.
    interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :record}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
                   (define defs (mcp/tools->sema s))
                   (define r-ok (mcp/call s "echo" {{:label "ok"}}))
                   (define r-err (mcp/call s "echo" {{:label "kaboom" :fail #t}}))
                   (mcp/close s)
                   (list (length defs) r-ok r-err)))"#,
            tape = sema_path(&tape)
        ))
        .expect("record tools->sema session");
    drop(server);

    // Replay offline via mcp/tools->sema handlers directly (both success and isError=true).
    let replay_interp = Interpreter::new();
    install_cassette(Cassette::load(tape.clone(), CassetteMode::Replay));
    let defs_val = replay_interp
        .eval_str(&format!(
            r#"(define s (mcp/connect {{:url "{url}"}}))
               (mcp/tools->sema s)"#
        ))
        .expect("replayed mcp/tools->sema should succeed offline");
    let defs = defs_val.as_seq().expect("list of tool defs");
    assert_eq!(defs.len(), 1);
    let td = defs[0].as_tool_def_rc().expect("tool definition");
    let handler = td.handler.as_native_fn_rc().expect("native handler");
    let ctx = sema_core::EvalContext::new();
    // Ordered parameters are sorted alphabetically: [:fail :label].
    let ok_val = (handler.func)(&ctx, &[Value::nil(), Value::string("ok")])
        .expect("replayed mcp/tools->sema handler should succeed offline");
    assert_eq!(ok_val.as_str(), Some("ok#1"));
    let err_val = (handler.func)(&ctx, &[Value::bool(true), Value::string("kaboom")])
        .expect_err("replayed isError=true tool result must return an error");
    assert!(
        err_val.to_string().contains("kaboom#2"),
        "expected recorded error detail, got: {err_val}"
    );
    replay_interp.eval_str("(mcp/close s)").unwrap();

    // Verify :tools manifest filtering still applies on replayed connections.
    let mut cfg = std::collections::BTreeMap::new();
    cfg.insert(Value::keyword("url"), Value::string(&url));
    let restricted = connect_from_config(
        &Value::map(cfg),
        ConnectOpts {
            interactive_auth: false,
            allowed_tools: Some(vec!["other-tool".to_string()]),
        },
    )
    .expect("replayed connect_from_config should succeed offline");
    replay_interp.global_env().set_str("restricted", restricted);
    let filtered = replay_interp
        .eval_str("(mcp/tools->sema restricted)")
        .expect("replayed filtered mcp/tools->sema");
    assert!(
        filtered.as_seq().expect("list").is_empty(),
        "allowed_tools filter must still strip undeclared tools on replay"
    );
    let denied_call = replay_interp
        .eval_str(r#"(mcp/call restricted "echo" {:label "ok"})"#)
        .expect_err("undeclared tool must be rejected even on replay");
    assert!(denied_call.to_string().contains(":tools manifest"));
    replay_interp.eval_str("(mcp/close restricted)").unwrap();
    take_cassette();

    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}

#[test]
fn auto_mode_deferred_connect_via_mcp_tools_and_recovers_after_failed_lazy_connect() {
    let tape = tape_path();
    let (server, port) = start_http_auth_server();
    let url = format!("http://127.0.0.1:{port}/mcp");

    let interp = Interpreter::new();
    // Record connect ONLY (no tools/list on tape).
    interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :record}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
                   (mcp/close s)))"#,
            tape = sema_path(&tape)
        ))
        .expect("record connect only");

    // In :auto mode with BAD credentials, connect hits tape (deferred) and
    // mcp/tools triggers lazy connect, which fails cleanly without a nested
    // "Evaluation error: Evaluation error:" prefix and keeps the handle usable
    // for close.
    let bad_err = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :auto}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer WRONG"}}}}))
                   (try
                     (mcp/tools s)
                     (catch e
                       (mcp/close s)
                       (:message e)))))"#,
            tape = sema_path(&tape)
        ))
        .expect("caught deferred connect failure");
    let bad_msg = bad_err.as_str().expect("error string");
    assert!(
        !bad_msg.contains("Evaluation error:"),
        "deferred connect error must not nest an Evaluation error prefix: {bad_msg}"
    );

    // With valid credentials in :auto mode, mcp/tools lazily connects, fetches
    // tools/list, and records it to the tape.
    let count = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :auto}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
                   (define tools (mcp/tools s))
                   (mcp/close s)
                   (length tools)))"#,
            tape = sema_path(&tape)
        ))
        .expect("deferred mcp/tools should lazily connect and record");
    assert_eq!(count.as_int(), Some(1));

    // Stop the server: mcp/tools now replays offline.
    drop(server);
    let replayed_count = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :replay}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"}}))
                   (define tools (mcp/tools s))
                   (mcp/close s)
                   (length tools)))"#,
            tape = sema_path(&tape)
        ))
        .expect("recorded tools/list must now replay offline");
    assert_eq!(replayed_count.as_int(), Some(1));

    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}

#[test]
fn sandbox_denies_connect_even_during_cassette_replay() {
    let tape = tape_path();
    let (server, port) = start_http_auth_server();
    let url = format!("http://127.0.0.1:{port}/mcp");

    let unrestricted = Interpreter::new();
    unrestricted
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :record}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
                   (mcp/close s)))"#,
            tape = sema_path(&tape)
        ))
        .expect("record http connect");
    drop(server);

    // Deny NETWORK: mcp/connect {:url ...} must still be refused even in :replay mode.
    let no_net = InterpreterBuilder::new()
        .with_sandbox(Sandbox::deny(Caps::NETWORK))
        .build();
    install_cassette(Cassette::load(tape.clone(), CassetteMode::Replay));
    let net_err = no_net
        .eval_str(&format!(r#"(mcp/connect {{:url "{url}"}})"#))
        .expect_err("NETWORK denial must block http mcp/connect even on replay");
    assert!(
        net_err.to_string().contains("Permission denied"),
        "expected Permission denied, got: {net_err}"
    );
    take_cassette();

    // Deny PROCESS: mcp/connect {:command ...} must still be refused even in :replay mode.
    let no_proc = InterpreterBuilder::new()
        .with_sandbox(Sandbox::deny(Caps::PROCESS))
        .build();
    install_cassette(Cassette::load(tape.clone(), CassetteMode::Replay));
    let proc_err = no_proc
        .eval_str(r#"(mcp/connect {:command "python3" :args ["-c" "pass"]})"#)
        .expect_err("PROCESS denial must block stdio mcp/connect even on replay");
    assert!(
        proc_err.to_string().contains("Permission denied"),
        "expected Permission denied, got: {proc_err}"
    );
    take_cassette();

    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}

#[test]
fn embedded_interpreter_agent_over_mcp_replays_offline_without_server_or_provider() {
    let tape = tape_path();
    let (server, port) = start_http_auth_server();
    let url = format!("http://127.0.0.1:{port}/mcp");

    // Embedded Rust host via `InterpreterBuilder::new().build()` records an
    // end-to-end agent turn: LLM tool call -> MCP tools->sema -> LLM final reply.
    let interp = InterpreterBuilder::new().build();
    sema_llm::builtins::register_test_provider(Box::new(
        sema_llm::fake::FakeProvider::builder("fake")
            .model("fake-model")
            .tool_call("call_1", "echo", serde_json::json!({ "label": "embedded" }))
            .reply("agent-finished")
            .build(),
    ));
    let recorded = interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :record}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"
                                            :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
                   (defagent bot
                     {{:system "Use echo" :model "fake-model"
                       :tools (mcp/tools->sema s) :max-turns 4}})
                   (define ans (agent/run bot "echo embedded"))
                   (mcp/close s)
                   ans))"#,
            tape = sema_path(&tape)
        ))
        .expect("embedded record run should succeed");
    assert_eq!(recorded.as_str(), Some("agent-finished"));

    // Shut down the MCP server and install an LLM provider that errors if called.
    drop(server);
    let replay_interp = InterpreterBuilder::new().build();
    sema_llm::builtins::register_test_provider(Box::new(
        sema_llm::fake::FakeProvider::builder("fake")
            .model("fake-model")
            .error(sema_llm::types::LlmError::Api {
                status: 500,
                message: "provider must not be called on replay".into(),
            })
            .build(),
    ));
    let replayed = replay_interp
        .eval_str(&format!(
            r#"(llm/with-cassette "{tape}" {{:mode :replay}}
                 (fn ()
                   (define s (mcp/connect {{:url "{url}"}}))
                   (defagent bot
                     {{:system "Use echo" :model "fake-model"
                       :tools (mcp/tools->sema s) :max-turns 4}})
                   (define ans (agent/run bot "echo embedded"))
                   (mcp/close s)
                   ans))"#,
            tape = sema_path(&tape)
        ))
        .expect("embedded replay must succeed with dead MCP server and failing LLM provider");
    assert_eq!(replayed, recorded);

    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}

#[test]
fn notebook_engine_with_mcp_factory_records_resets_and_replays_offline() {
    let tape = tape_path();
    let (server, port) = start_http_auth_server();
    let url = format!("http://127.0.0.1:{port}/mcp");

    let factory: sema_notebook::InterpreterFactory = std::sync::Arc::new(|| {
        let sandbox = Sandbox::allow_all();
        let interpreter = sema_eval::Interpreter::new_with_sandbox(&sandbox);
        sema_mcp::register_mcp_builtins(&interpreter.global_env, &sandbox);
        interpreter
    });

    let mut nb = sema_notebook::Notebook::new("MCP Cassette Test");
    let c1 = nb.add_code_cell(&format!(
        r#"(define s (mcp/connect {{:url "{url}"
                                    :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))"#
    ));
    let c2 = nb.add_code_cell(r#"(list (length (mcp/tools s)) (mcp/call s "echo" {:label "nb"}))"#);
    let c3 = nb.add_code_cell("(mcp/close s) (llm/cassette-save)");

    let mut engine = sema_notebook::Engine::with_factory(nb, factory);
    // Ambient cassette (the same scope `SEMA_LLM_CASSETTE` installs) is inherited
    // by every cell root via `LlmDynScope`.
    install_cassette(Cassette::load(tape.clone(), CassetteMode::Record));
    assert_eq!(
        engine
            .eval_cell(&c1)
            .expect("record cell 1")
            .output
            .output_type,
        sema_notebook::format::OutputType::Value
    );
    let rec_out = engine.eval_cell(&c2).expect("record cell 2");
    assert_eq!(rec_out.output.display, r#"(1 "nb#1")"#);
    let save_out = engine.eval_cell(&c3).expect("record cell 3");
    assert_eq!(save_out.output.display, "#t");
    take_cassette().expect("cassette active").save().unwrap();

    // Stop server, reset kernel (proves factory re-registers mcp/* builtins),
    // strip auth headers from cell 1, install :replay, and re-run offline.
    drop(server);
    engine.reset();
    engine.notebook.cells[0].source = format!(r#"(define s (mcp/connect {{:url "{url}"}}))"#);
    install_cassette(Cassette::load(tape.clone(), CassetteMode::Replay));
    assert_eq!(
        engine
            .eval_cell(&c1)
            .expect("replay cell 1")
            .output
            .output_type,
        sema_notebook::format::OutputType::Value
    );
    let rep_out = engine.eval_cell(&c2).expect("replay cell 2");
    assert_eq!(rep_out.output.display, r#"(1 "nb#1")"#);
    assert_eq!(
        engine
            .eval_cell(&c3)
            .expect("replay cell 3")
            .output
            .output_type,
        sema_notebook::format::OutputType::Value
    );
    take_cassette();

    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}

#[test]
fn notebook_setup_cell_cassette_load_records_and_replays_mcp_across_cells() {
    let tape = tape_path();
    let (server, port) = start_http_auth_server();
    let url = format!("http://127.0.0.1:{port}/mcp");

    let factory: sema_notebook::InterpreterFactory = std::sync::Arc::new(|| {
        let sandbox = Sandbox::allow_all();
        let interpreter = sema_eval::Interpreter::new_with_sandbox(&sandbox);
        sema_mcp::register_mcp_builtins(&interpreter.global_env, &sandbox);
        interpreter
    });

    let mut nb = sema_notebook::Notebook::new("MCP Setup Cell Cassette Test");
    let c1 = nb.add_code_cell(&format!(
        r#"(llm/cassette-load "{tape}" {{:mode :auto}})"#,
        tape = sema_path(&tape)
    ));
    let c2 = nb.add_code_cell(&format!(
        r#"(define s (mcp/connect {{:url "{url}"
                                    :headers {{"Authorization" "Bearer secret-live-token-xyz"}}}}))
           (list (length (mcp/tools s)) (mcp/call s "echo" {{:label "setup-cell"}}))"#
    ));
    let c3 = nb.add_code_cell("(mcp/close s) (llm/cassette-save)");

    let mut engine = sema_notebook::Engine::with_factory(nb, factory);
    assert_eq!(
        engine
            .eval_cell(&c1)
            .expect("record setup cell")
            .output
            .output_type,
        sema_notebook::format::OutputType::Value
    );
    let rec_out = engine.eval_cell(&c2).expect("record mcp cell");
    assert_eq!(rec_out.output.display, r#"(1 "setup-cell#1")"#);
    let save_out = engine.eval_cell(&c3).expect("save cell");
    assert_eq!(save_out.output.display, "#t");

    // Tape is durably on disk right after `(llm/cassette-save)` returns `#t`.
    let raw_tape = std::fs::read_to_string(&tape).expect("tape saved durably");
    assert!(raw_tape.contains("mcp-connect"));
    assert!(raw_tape.contains("mcp-tools"));
    assert!(raw_tape.contains("mcp-call"));

    // Stop server, reset kernel, switch setup cell to :replay and drop headers.
    drop(server);
    engine.reset();
    engine.notebook.cells[0].source = format!(
        r#"(llm/cassette-load "{tape}" {{:mode :replay}})"#,
        tape = sema_path(&tape)
    );
    engine.notebook.cells[1].source = format!(
        r#"(define s (mcp/connect {{:url "{url}"}}))
           (list (length (mcp/tools s)) (mcp/call s "echo" {{:label "setup-cell"}}))"#
    );

    assert_eq!(
        engine
            .eval_cell(&c1)
            .expect("replay setup cell")
            .output
            .output_type,
        sema_notebook::format::OutputType::Value
    );
    let rep_out = engine.eval_cell(&c2).expect("replay mcp cell");
    assert_eq!(rep_out.output.display, r#"(1 "setup-cell#1")"#);
    let rep_save = engine.eval_cell(&c3).expect("replay close/save cell");
    assert_eq!(rep_save.output.display, "#t");

    let _ = std::fs::remove_dir_all(tape.parent().unwrap());
}
