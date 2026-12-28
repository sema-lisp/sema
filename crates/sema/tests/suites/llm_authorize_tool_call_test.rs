//! `agent/run` option `:authorize-tool-call`: a per-call decision made after the
//! arguments validate and before the tool handler runs.
//!
//! Every case runs twice: once on the blocking tool loop (`eval_str`) and once on
//! the cooperative runtime tool loop (`eval_str_via_runtime`). Both must give the
//! same results. A scripted `FakeProvider` supplies the tool calls and records the
//! messages the loop sends back, so the tests can check the correlated tool result
//! for each call id. Handlers count their own runs: a denied call must leave the
//! count unchanged.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;

use sema::{Interpreter, Value};
use sema_llm::builtins::{register_test_provider, reset_runtime_state};
use sema_llm::fake::{FakeProvider, FakeRecorder};
use sema_llm::types::ToolCall;
use serial_test::serial;

#[derive(Clone, Copy, Debug)]
enum Loop {
    Blocking,
    Cooperative,
}

const LOOPS: [Loop; 2] = [Loop::Blocking, Loop::Cooperative];

fn run(
    mode: Loop,
    src: &str,
    fake: FakeProvider,
) -> (Result<Value, sema_core::SemaError>, Arc<FakeRecorder>) {
    let interp = Interpreter::new();
    reset_runtime_state();
    let recorder = fake.recorder();
    register_test_provider(Box::new(fake));
    let result = match mode {
        Loop::Blocking => interp.eval_str(src),
        Loop::Cooperative => interp.eval_str_via_runtime(src),
    };
    (result, recorder)
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
        thought_signature: None,
        arguments_truncated: false,
    }
}

fn field(map: &Value, key: &str) -> Value {
    map.as_map_rc()
        .expect("map value")
        .get(&Value::keyword(key))
        .cloned()
        .unwrap_or_else(Value::nil)
}

fn items(value: &Value) -> Vec<Value> {
    value.as_list().expect("list value").to_vec()
}

fn text(value: &Value) -> String {
    value.as_str().expect("string value").to_string()
}

/// The text of the tool result the loop sent back for provider call `id`.
fn tool_result(recorder: &FakeRecorder, id: &str) -> String {
    recorder
        .requests()
        .iter()
        .flat_map(|request| request.messages.iter())
        .find(|message| message.tool_call_id.as_deref() == Some(id))
        .unwrap_or_else(|| panic!("no tool result for call {id}"))
        .content
        .to_text()
}

/// A tool `greet` with a defaulted parameter and a run counter, plus an agent.
const GREET_AGENT: &str = r#"
    (define handler-calls 0)
    (deftool greet "Greet someone"
      {:name {:type :string}
       :greeting {:type :string :default "hello"}}
      (lambda (name greeting)
        (set! handler-calls (+ handler-calls 1))
        (string-append greeting ", " name)))
    (defagent bot {:model "fake-model" :tools [greet] :max-turns 5})
    (define seen '())
    (define (record! call) (set! seen (append seen (list call))))
"#;

fn one_greet_call() -> FakeProvider {
    FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("c1", "greet", serde_json::json!({"name": "Oslo"}))
        .reply("done")
        .build()
}

#[test]
#[serial]
fn allow_runs_the_handler_once_with_the_id_tool_and_effective_args() {
    for mode in LOOPS {
        let src = format!(
            r#"{GREET_AGENT}
            (define answer
              (agent/run bot "go"
                {{:authorize-tool-call (lambda (call) (record! call) :allow)}}))
            {{:answer answer :calls handler-calls :seen seen}}"#
        );
        let (result, recorder) = run(mode, &src, one_greet_call());
        let value = result.unwrap_or_else(|e| panic!("{mode:?}: {e}"));

        assert_eq!(text(&field(&field(&value, "answer"), "response")), "done");
        assert_eq!(field(&value, "calls").as_int(), Some(1), "{mode:?}");
        let seen = items(&field(&value, "seen"));
        assert_eq!(seen.len(), 1, "{mode:?}: one authorization per call");
        assert_eq!(text(&field(&seen[0], "tool-call-id")), "c1");
        assert_eq!(text(&field(&seen[0], "tool")), "greet");
        // The model sent only :name. The request carries the default for :greeting.
        let args = field(&seen[0], "args");
        assert_eq!(text(&field(&args, "name")), "Oslo");
        assert_eq!(text(&field(&args, "greeting")), "hello");
        assert_eq!(tool_result(&recorder, "c1"), "hello, Oslo");
    }
}

#[test]
#[serial]
fn without_the_option_the_handler_runs_unchanged() {
    for mode in LOOPS {
        let src = format!(r#"{GREET_AGENT} (agent/run bot "go") handler-calls"#);
        let (result, _) = run(mode, &src, one_greet_call());
        assert_eq!(result.expect("run").as_int(), Some(1), "{mode:?}");
    }
}

#[test]
#[serial]
fn deny_skips_the_handler_and_the_run_continues() {
    for mode in LOOPS {
        let src = format!(
            r#"{GREET_AGENT}
            (define answer
              (agent/run bot "go" {{:authorize-tool-call (lambda (call) :deny)}}))
            {{:answer answer :calls handler-calls}}"#
        );
        let (result, recorder) = run(mode, &src, one_greet_call());
        let value = result.unwrap_or_else(|e| panic!("{mode:?}: {e}"));

        assert_eq!(field(&value, "calls").as_int(), Some(0), "{mode:?}");
        assert_eq!(text(&field(&field(&value, "answer"), "response")), "done");
        let denied = tool_result(&recorder, "c1");
        assert_eq!(
            denied, "Error: LLM error: tool call to 'greet' was not authorized",
            "{mode:?}"
        );
    }
}

#[test]
#[serial]
fn five_consecutive_denials_abort_the_run() {
    for mode in LOOPS {
        let fake = FakeProvider::builder("fake")
            .model("fake-model")
            .tool_calls(vec![
                call("d1", "greet", serde_json::json!({"name": "1"})),
                call("d2", "greet", serde_json::json!({"name": "2"})),
                call("d3", "greet", serde_json::json!({"name": "3"})),
                call("d4", "greet", serde_json::json!({"name": "4"})),
                call("d5", "greet", serde_json::json!({"name": "5"})),
            ])
            .reply("unreachable")
            .build();
        let src = format!(
            r#"{GREET_AGENT}
            (agent/run bot "go" {{:authorize-tool-call (lambda (call) :deny)}})"#
        );
        let (result, recorder) = run(mode, &src, fake);
        let error = result.expect_err("five consecutive denials must abort");
        assert!(
            error.to_string().contains("5 consecutive tool errors"),
            "{mode:?}: {error}"
        );
        assert_eq!(
            recorder.call_count(),
            1,
            "{mode:?}: no second provider round after abort"
        );
    }
}

#[test]
#[serial]
fn only_the_keyword_allow_runs_the_handler() {
    // Each call gets a different non-:allow decision. None may run the handler.
    for mode in LOOPS {
        let fake = FakeProvider::builder("fake")
            .model("fake-model")
            .tool_calls(vec![
                call("s", "greet", serde_json::json!({"name": "string"})),
                call("n", "greet", serde_json::json!({"name": "nil"})),
                call("t", "greet", serde_json::json!({"name": "true"})),
                call("k", "greet", serde_json::json!({"name": "other-keyword"})),
                call("a", "greet", serde_json::json!({"name": "allowed"})),
            ])
            .reply("done")
            .build();
        let src = format!(
            r#"{GREET_AGENT}
            (agent/run bot "go"
              {{:authorize-tool-call
                (lambda (call)
                  (cond
                    ((= (:tool-call-id call) "s") "allow")
                    ((= (:tool-call-id call) "n") nil)
                    ((= (:tool-call-id call) "t") #t)
                    ((= (:tool-call-id call) "k") :yes)
                    (else :allow)))}})
            handler-calls"#
        );
        let (result, recorder) = run(mode, &src, fake);
        assert_eq!(result.expect("run").as_int(), Some(1), "{mode:?}");
        for id in ["s", "n", "t", "k"] {
            assert!(
                tool_result(&recorder, id).contains("was not authorized"),
                "{mode:?}: call {id}"
            );
        }
        assert_eq!(tool_result(&recorder, "a"), "hello, allowed");
    }
}

#[test]
#[serial]
fn a_callback_error_denies_and_keeps_its_details_out_of_history() {
    for mode in LOOPS {
        let src = format!(
            r#"{GREET_AGENT}
            (agent/run bot "go"
              {{:authorize-tool-call (lambda (call) (error "secret-detail-7731"))}})
            handler-calls"#
        );
        let (result, recorder) = run(mode, &src, one_greet_call());
        assert_eq!(result.expect("run").as_int(), Some(0), "{mode:?}");
        assert!(tool_result(&recorder, "c1").contains("was not authorized"));
        for request in recorder.requests() {
            for message in &request.messages {
                assert!(
                    !message.content.to_text().contains("secret-detail-7731"),
                    "{mode:?}: callback error leaked into history"
                );
            }
        }
    }
}

#[test]
#[serial]
fn invalid_arguments_fail_before_the_authorizer_is_asked() {
    for mode in LOOPS {
        let fake = FakeProvider::builder("fake")
            .model("fake-model")
            .tool_call("c1", "greet", serde_json::json!({"name": 42}))
            .reply("done")
            .build();
        let src = format!(
            r#"{GREET_AGENT}
            (agent/run bot "go"
              {{:authorize-tool-call (lambda (call) (record! call) :allow)}})
            {{:calls handler-calls :asked (length seen)}}"#
        );
        let (result, recorder) = run(mode, &src, fake);
        let value = result.unwrap_or_else(|e| panic!("{mode:?}: {e}"));
        assert_eq!(field(&value, "asked").as_int(), Some(0), "{mode:?}");
        assert_eq!(field(&value, "calls").as_int(), Some(0), "{mode:?}");
        assert!(tool_result(&recorder, "c1").contains("invalid arguments for tool 'greet'"));
    }
}

#[test]
#[serial]
fn identical_calls_with_distinct_ids_get_distinct_decisions() {
    for mode in LOOPS {
        let fake = FakeProvider::builder("fake")
            .model("fake-model")
            .tool_calls(vec![
                call("first", "greet", serde_json::json!({"name": "Oslo"})),
                call("second", "greet", serde_json::json!({"name": "Oslo"})),
                call("third", "greet", serde_json::json!({"name": "Oslo"})),
            ])
            .reply("done")
            .build();
        let src = format!(
            r#"{GREET_AGENT}
            (agent/run bot "go"
              {{:authorize-tool-call
                (lambda (call)
                  (record! call)
                  (if (= (:tool-call-id call) "second") :deny :allow))}})
            {{:calls handler-calls :ids (map (fn (c) (:tool-call-id c)) seen)}}"#
        );
        let (result, recorder) = run(mode, &src, fake);
        let value = result.unwrap_or_else(|e| panic!("{mode:?}: {e}"));

        assert_eq!(field(&value, "calls").as_int(), Some(2), "{mode:?}");
        let ids: Vec<String> = items(&field(&value, "ids")).iter().map(text).collect();
        assert_eq!(ids, ["first", "second", "third"], "{mode:?}");
        assert_eq!(tool_result(&recorder, "first"), "hello, Oslo");
        assert!(tool_result(&recorder, "second").contains("was not authorized"));
        assert_eq!(tool_result(&recorder, "third"), "hello, Oslo");
    }
}

#[test]
#[serial]
fn on_tool_call_events_carry_the_call_id_and_a_denial_ends_the_call_once() {
    for mode in LOOPS {
        let fake = FakeProvider::builder("fake")
            .model("fake-model")
            .tool_calls(vec![
                call("ok", "greet", serde_json::json!({"name": "a"})),
                call("no", "greet", serde_json::json!({"name": "b"})),
            ])
            .reply("done")
            .build();
        let src = format!(
            r#"{GREET_AGENT}
            (define events '())
            (agent/run bot "go"
              {{:on-tool-call
                (lambda (e)
                  (set! events
                    (append events (list (list (:event e) (:tool-call-id e) (:error e))))))
                :authorize-tool-call
                (lambda (call) (if (= (:tool-call-id call) "no") :deny :allow))}})
            events"#
        );
        let (result, _) = run(mode, &src, fake);
        let events: Vec<(String, String, bool)> = items(&result.expect("run"))
            .iter()
            .map(|event| {
                let parts = items(event);
                (text(&parts[0]), text(&parts[1]), parts[2].is_truthy())
            })
            .collect();
        let expected = [
            ("start", "ok", false),
            ("end", "ok", false),
            ("start", "no", false),
            ("end", "no", true),
        ]
        .map(|(a, b, c)| (a.to_string(), b.to_string(), c));
        assert_eq!(events, expected, "{mode:?}");
    }
}

#[test]
#[serial]
fn a_non_callable_option_is_rejected_before_any_provider_round() {
    for mode in LOOPS {
        let src = format!(r#"{GREET_AGENT} (agent/run bot "go" {{:authorize-tool-call "yes"}})"#);
        let (result, recorder) = run(mode, &src, one_greet_call());
        let error = result.expect_err("a string is not a function");
        assert!(error.to_string().contains("authorize-tool-call"), "{error}");
        assert_eq!(recorder.call_count(), 0, "{mode:?}");
    }
}

#[test]
#[serial]
fn a_suspending_authorizer_parks_the_task_and_siblings_run() {
    // The authorizer waits on a channel. A sibling task answers it later. This only
    // completes if the cooperative loop parks the task instead of blocking the VM.
    let src = format!(
        r#"{GREET_AGENT}
        (define gate (channel/new 1))
        (define worker
          (async/spawn
            (fn ()
              (agent/run bot "go" {{:authorize-tool-call (lambda (call) (channel/recv gate))}}))))
        (async/spawn (fn () (async/sleep 30) (channel/send gate :allow)))
        (async/await worker)
        handler-calls"#
    );
    let (result, _) = run(Loop::Cooperative, &src, one_greet_call());
    assert_eq!(result.expect("run").as_int(), Some(1));
}

#[test]
#[serial]
fn cancelling_while_the_authorizer_waits_leaves_the_handler_uncalled() {
    let src = format!(
        r#"{GREET_AGENT}
        (define gate (channel/new 1))
        (define worker
          (async/spawn
            (fn ()
              (agent/run bot "go" {{:authorize-tool-call (lambda (call) (channel/recv gate))}}))))
        (async/sleep 50)
        (async/cancel worker)
        (define outcome (try (async/await worker) (catch e :cancelled)))
        ;; A reply that arrives after the cancel must change nothing.
        (channel/send gate :allow)
        (async/sleep 30)
        {{:outcome outcome :calls handler-calls}}"#
    );
    let (result, recorder) = run(Loop::Cooperative, &src, one_greet_call());
    let value = result.expect("run");
    assert_eq!(field(&value, "calls").as_int(), Some(0));
    assert_eq!(
        field(&value, "outcome").as_keyword().as_deref(),
        Some("cancelled")
    );
    assert_eq!(
        recorder.call_count(),
        1,
        "the turn stopped at the tool round: no second provider round"
    );
}

/// An MCP server whose `tools/call` handler appends the tool name to a log file.
fn logging_server(log: &str) -> String {
    format!(
        r#"
import json, sys
def send(m):
    sys.stdout.write(json.dumps(m) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    r = json.loads(line); method = r.get("method"); rid = r.get("id")
    if rid is None:
        continue
    if method == "initialize":
        send({{"jsonrpc": "2.0", "id": rid, "result": {{
            "protocolVersion": "2024-11-05", "capabilities": {{}},
            "serverInfo": {{"name": "logging", "version": "1"}}}}}})
    elif method == "tools/list":
        send({{"jsonrpc": "2.0", "id": rid, "result": {{"tools": [
            {{"name": "echo", "description": "Echo a string",
              "inputSchema": {{"type": "object",
                              "properties": {{"text": {{"type": "string"}}}},
                              "required": ["text"]}}}}]}}}})
    elif method == "tools/call":
        with open({log:?}, "a") as f:
            f.write(r["params"]["name"] + "\n")
        args = r["params"].get("arguments", {{}})
        send({{"jsonrpc": "2.0", "id": rid, "result": {{
            "content": [{{"type": "text", "text": args.get("text", "")}}],
            "isError": False}}}})
    else:
        send({{"jsonrpc": "2.0", "id": rid,
              "error": {{"code": -32601, "message": "Method not found"}}}})
"#
    )
}

#[test]
#[serial]
fn a_denied_mcp_tool_sends_no_invocation_to_the_server() {
    for mode in LOOPS {
        let log = std::env::temp_dir().join(format!(
            "sema-authorize-mcp-{}-{:?}.log",
            std::process::id(),
            mode
        ));
        let _ = std::fs::remove_file(&log);
        let script = serde_json::to_string(&logging_server(&log.to_string_lossy())).unwrap();
        let fake = FakeProvider::builder("fake")
            .model("fake-model")
            .tool_calls(vec![
                call("denied", "echo", serde_json::json!({"text": "no"})),
                call("allowed", "echo", serde_json::json!({"text": "yes"})),
            ])
            .reply("done")
            .build();
        let src = format!(
            r#"
            (define server (mcp/connect {{:command "python3" :args ["-c" {script}]}}))
            (defagent mcp-bot {{:model "fake-model" :tools (mcp/tools->sema server) :max-turns 5}})
            (agent/run mcp-bot "go"
              {{:authorize-tool-call
                (lambda (call) (if (= (:tool-call-id call) "denied") :deny :allow))}})
            (mcp/close server)
            "ok""#
        );
        let (result, recorder) = run(mode, &src, fake);
        result.unwrap_or_else(|e| panic!("{mode:?}: {e}"));

        let logged = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(
            logged.lines().collect::<Vec<_>>(),
            ["echo"],
            "{mode:?}: only the allowed call may reach the server"
        );
        assert!(tool_result(&recorder, "denied").contains("was not authorized"));
        assert_eq!(tool_result(&recorder, "allowed"), "yes");
        let _ = std::fs::remove_file(&log);
    }
}
