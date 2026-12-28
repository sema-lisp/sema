//! Deterministic, key-free tests of the LLM/agent paths using a scripted
//! `FakeProvider`. This is the regression oracle for the agent tool loop —
//! including the round-2 tool-result message shape that the Phase 2 fix targets.
//!
//! No network, no API keys: `register_test_provider` installs the fake as the
//! default provider into the thread-local registry the runtime reads from.

use std::sync::Arc;

use sema_core::Value;
use sema_eval::Interpreter;
use sema_llm::builtins::{register_test_provider, reset_runtime_state};
use sema_llm::fake::{FakeProvider, FakeRecorder};

/// Build an interpreter, install `fake` as the default provider, run `src`.
/// Returns the eval result plus the recorder handle for asserting on the exact
/// requests the runtime built.
fn eval_with_fake(
    src: &str,
    fake: FakeProvider,
) -> (Result<Value, sema_core::SemaError>, Arc<FakeRecorder>) {
    let interp = Interpreter::new();
    // Fresh provider state, then install the fake as default.
    reset_runtime_state();
    let recorder = fake.recorder();
    register_test_provider(Box::new(fake));
    let result = interp.eval_str_compiled(src);
    (result, recorder)
}

#[test]
fn llm_complete_returns_scripted_text() {
    let fake = FakeProvider::builder("fake").reply("hello there").build();
    let (result, recorder) = eval_with_fake(r#"(llm/complete "say hi")"#, fake);
    let val = result.expect("llm/complete should succeed against the fake");
    assert_eq!(val.as_str(), Some("hello there"));
    assert_eq!(recorder.call_count(), 1);
}

#[test]
fn agent_loop_completes_with_tool_call() {
    // Round 1: the model emits a tool call. Round 2 (after the tool result is fed
    // back): the model returns the final answer.
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("call_1", "get-weather", serde_json::json!({"city": "Oslo"}))
        .reply("It is sunny in Oslo.")
        .build();

    let src = r#"
        (deftool get-weather
          "Get current weather for a city"
          {:city {:type :string :description "City name"}}
          (lambda (city)
            (format "{\"city\": \"~a\", \"temp\": 22, \"condition\": \"sunny\"}" city)))

        (defagent weather-bot
          {:model "fake-model"
           :system "You are a weather assistant. Use tools. Be concise."
           :tools [get-weather]
           :max-turns 5})

        (agent/run weather-bot "What's the weather in Oslo?")
    "#;

    let (result, recorder) = eval_with_fake(src, fake);
    let val = result.expect("agent/run should complete against the fake");

    // The agent loop ran two provider rounds and returned the final answer.
    assert_eq!(val.as_str(), Some("It is sunny in Oslo."));
    assert_eq!(
        recorder.call_count(),
        2,
        "expected exactly 2 provider rounds (tool call, then final answer)"
    );

    // Round 2 must carry MORE messages than round 1 — i.e. the assistant turn and
    // the tool result were fed back into history. (The strict correlation check —
    // that the tool result is a correlated `role:tool` / tool_result message with
    // a tool_call_id — is asserted in `agent_loop_round2_is_correlated` once the
    // Phase 2 message model lands.)
    let reqs = recorder.requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[1].messages.len() > reqs[0].messages.len(),
        "round 2 should include the fed-back tool result"
    );
}

/// Issue #86: the 3-arg (opts) form of `agent/run` folds this turn's OWN cumulative
/// usage into the result map as `:usage`, summed across every round of the tool loop —
/// not just the most recent round (`llm/last-usage`) and not polluted by other calls in
/// the process (`llm/session-usage`). A `llm/complete` warmup call before the agent run
/// proves the isolation: its 100/50 tokens must NOT leak into `:usage`, but must still
/// land in the untouched, process-global `llm/session-usage`.
#[test]
fn agent_run_result_map_carries_this_turns_usage() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .reply_with_usage("warmup done", 100, 50)
        .tool_call("call_1", "get-weather", serde_json::json!({"city": "Oslo"}))
        .reply_with_usage("It is sunny in Oslo.", 20, 8)
        .build();

    let src = r#"
        (deftool get-weather "Get weather"
          {:city {:type :string}}
          (lambda (city) "sunny"))
        (defagent weather-bot
          {:model "fake-model" :tools [get-weather] :max-turns 5})
        (llm/complete "warmup")
        (list (:usage (agent/run weather-bot "weather in Oslo?" {}))
              (:total-tokens (llm/session-usage)))
    "#;

    let (result, recorder) = eval_with_fake(src, fake);
    let val = result.expect("agent/run should complete against the fake");
    let items = val.as_seq().expect("result is a list");
    let usage = items[0].as_map_rc().expect(":usage is a map");

    assert_eq!(recorder.call_count(), 3, "warmup + 2 agent rounds");
    // tool_call round (fake default 10/5) + reply round (20/8) = 30/13 — the warmup's
    // 100/50 must not appear here.
    assert_eq!(
        usage
            .get(&Value::keyword("prompt-tokens"))
            .and_then(|v| v.as_int()),
        Some(30)
    );
    assert_eq!(
        usage
            .get(&Value::keyword("completion-tokens"))
            .and_then(|v| v.as_int()),
        Some(13)
    );
    assert_eq!(
        usage
            .get(&Value::keyword("total-tokens"))
            .and_then(|v| v.as_int()),
        Some(43)
    );
    assert_eq!(
        usage.get(&Value::keyword("calls")).and_then(|v| v.as_int()),
        Some(2),
        "two billed provider round trips this turn"
    );
    // fake-model is unpriced — no :cost-usd key, mirroring llm/last-usage's convention.
    assert!(usage.get(&Value::keyword("cost-usd")).is_none());

    // The warmup's tokens (100+50=150) plus the agent's own 43 land in the
    // untouched, process-global session accumulator.
    assert_eq!(items[1].as_int(), Some(193));
}

/// Strict oracle for the Phase 2 tool-result protocol fix: round 2 must echo the
/// assistant's tool_calls and send the result as a correlated tool message
/// (`tool_call_id` matching the call). This is what OpenAI-family providers
/// require; before the fix the loop stuffed the result into plain user text with
/// no correlation, so the same agent looped to max-turns and returned empty.
#[test]
fn agent_loop_round2_is_correlated() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("call_1", "get-weather", serde_json::json!({"city": "Oslo"}))
        .reply("It is sunny in Oslo.")
        .build();

    let src = r#"
        (deftool get-weather "Get weather"
          {:city {:type :string}}
          (lambda (city) "sunny"))
        (defagent weather-bot
          {:model "fake-model" :tools [get-weather] :max-turns 5})
        (agent/run weather-bot "weather in Oslo?")
    "#;

    let (result, recorder) = eval_with_fake(src, fake);
    result.expect("agent/run should complete");

    let reqs = recorder.requests();
    let round2 = &reqs[1];
    // An assistant message echoing the tool_calls...
    assert!(
        round2
            .messages
            .iter()
            .any(|m| m.role == "assistant" && !m.tool_calls.is_empty()),
        "round 2 must echo the assistant's tool_calls"
    );
    // ...followed by a correlated tool-result message keyed by the call id.
    assert!(
        round2
            .messages
            .iter()
            .any(|m| m.tool_call_id.as_deref() == Some("call_1")),
        "round 2 must include a tool result correlated by tool_call_id"
    );
}

#[test]
fn vm_compiled_tool_handler_args_bind_by_declaration_order() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call(
            "call_1",
            "capture",
            serde_json::json!({"path": "PATH", "content": "CONTENT"}),
        )
        .reply("done")
        .build();

    let src = r#"
        (deftool capture "Capture argument binding order"
          {:path {:type :string}
           :content {:type :string}}
          (fn (path content)
            (string-append "path=" path ";content=" content)))
        (defagent bot {:model "fake-model" :tools [capture] :max-turns 5})
        (agent/run bot "call capture")
    "#;

    let (result, recorder) = eval_with_fake(src, fake);
    result.expect("agent/run should complete");

    let reqs = recorder.requests();
    let round2 = &reqs[1];
    let tool_msg = round2
        .messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("call_1"))
        .expect("round 2 must include the capture tool result");
    assert_eq!(
        tool_msg.content.to_text(),
        "path=PATH;content=CONTENT",
        "tool JSON args must bind to VM-compiled handler params by declaration order"
    );
}

#[test]
fn tool_handler_with_unused_param_binds_by_declaration_order() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call(
            "call_1",
            "capture",
            serde_json::json!({"path": "PATH", "content": "CONTENT"}),
        )
        .reply("done")
        .build();

    let src = r#"
        (deftool capture "handler ignores its first param"
          {:path {:type :string}
           :content {:type :string}}
          (fn (path content)
            (string-append "content-only=" content)))
        (defagent bot {:model "fake-model" :tools [capture] :max-turns 5})
        (agent/run bot "call capture")
    "#;

    let (result, recorder) = eval_with_fake(src, fake);
    result.expect("agent/run should complete");

    let reqs = recorder.requests();
    let round2 = &reqs[1];
    let tool_msg = round2
        .messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("call_1"))
        .expect("round 2 must include the capture tool result");
    assert_eq!(
        tool_msg.content.to_text(),
        "content-only=CONTENT",
        "an unused parameter must not shift the binding of later ones"
    );
}

#[test]
fn zero_arity_tool_handler_receives_no_args() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("call_1", "ping", serde_json::json!({}))
        .reply("done")
        .build();

    let src = r#"
        (deftool ping "no parameters" {} (fn () "pong"))
        (defagent bot {:model "fake-model" :tools [ping] :max-turns 5})
        (agent/run bot "call ping")
    "#;

    let (result, recorder) = eval_with_fake(src, fake);
    result.expect("agent/run should complete");

    let reqs = recorder.requests();
    let round2 = &reqs[1];
    let tool_msg = round2
        .messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("call_1"))
        .expect("round 2 must include the ping tool result");
    assert_eq!(tool_msg.content.to_text(), "pong");
}

// ── Phase 3: recoverable tool errors + argument validation ──────────────────

/// A handler that throws on round 1 must NOT abort the run; the error is fed back
/// and the model recovers on round 2.
#[test]
fn tool_handler_error_is_recoverable() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("c1", "flaky", serde_json::json!({"x": "bad"}))
        .reply("recovered")
        .build();
    let src = r#"
        (deftool flaky "A flaky tool" {:x {:type :string}}
          (lambda (x) (if (= x "bad") (throw "boom") "ok")))
        (defagent bot {:model "fake-model" :tools [flaky] :max-turns 5})
        (agent/run bot "use the tool")
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    let val = result.expect("agent/run must not abort on a tool error");
    assert_eq!(val.as_str(), Some("recovered"));
    assert_eq!(
        recorder.call_count(),
        2,
        "loop should continue after the tool error"
    );
}

/// A wrong-typed argument is rejected by schema validation (before the handler
/// runs), fed back, and the model retries successfully.
#[test]
fn tool_arg_validation_is_recoverable() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("c1", "calc", serde_json::json!({"n": "not-a-number"}))
        .reply("validated-ok")
        .build();
    let src = r#"
        (deftool calc "Needs a number" {:n {:type :number}}
          (lambda (n) (str n)))
        (defagent bot {:model "fake-model" :tools [calc] :max-turns 5})
        (agent/run bot "call calc")
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    let val = result.expect("agent/run must not abort on an arg validation error");
    assert_eq!(val.as_str(), Some("validated-ok"));
    assert_eq!(recorder.call_count(), 2);
}

/// Runaway error loops are bounded: 5 consecutive failing tool calls abort.
#[test]
fn consecutive_tool_errors_abort() {
    let mut b = FakeProvider::builder("fake").model("fake-model");
    for i in 0..6 {
        b = b.tool_call(&format!("c{i}"), "flaky", serde_json::json!({"x": "bad"}));
    }
    let fake = b.build();
    let src = r#"
        (deftool flaky "Always fails" {:x {:type :string}}
          (lambda (x) (throw "boom")))
        (defagent bot {:model "fake-model" :tools [flaky] :max-turns 10})
        (agent/run bot "go")
    "#;
    let (result, _recorder) = eval_with_fake(src, fake);
    let err = result.expect_err("runaway tool errors must abort");
    assert!(
        err.to_string().contains("consecutive tool errors"),
        "expected a consecutive-tool-errors abort, got: {err}"
    );
}

// ── Phase 4: network resilience (retry/backoff) ─────────────────────────────

use sema_llm::builtins::set_retry_base_ms;
use sema_llm::types::LlmError;

/// A transient 5xx is retried (broadened beyond 429) and the next attempt
/// succeeds. Backoff base is zeroed so the test asserts on attempt count, no sleep.
#[test]
fn transient_5xx_is_retried() {
    let fake = FakeProvider::builder("fake")
        .error(LlmError::Api {
            status: 503,
            message: "service unavailable".into(),
        })
        .reply("after-retry")
        .build();
    let recorder = fake.recorder();
    let interp = Interpreter::new();
    reset_runtime_state();
    set_retry_base_ms(0); // no real sleeping
    register_test_provider(Box::new(fake));
    let val = interp
        .eval_str_compiled(r#"(llm/complete "hi")"#)
        .expect("should succeed after retrying the 5xx");
    assert_eq!(val.as_str(), Some("after-retry"));
    assert_eq!(recorder.call_count(), 2, "expected one retry after the 5xx");
}

/// A rate-limit (429) is retried too.
#[test]
fn rate_limit_is_retried() {
    let fake = FakeProvider::builder("fake")
        .error(LlmError::RateLimited { retry_after_ms: 1 })
        .reply("ok")
        .build();
    let recorder = fake.recorder();
    let interp = Interpreter::new();
    reset_runtime_state();
    set_retry_base_ms(0);
    register_test_provider(Box::new(fake));
    let val = interp.eval_str_compiled(r#"(llm/complete "hi")"#).unwrap();
    assert_eq!(val.as_str(), Some("ok"));
    assert_eq!(recorder.call_count(), 2);
}

// ── Cache: a hit must not re-charge usage/cost or call the provider ─────────

#[test]
fn cache_hit_does_not_recharge_usage() {
    // One scripted reply only: if the cache served the 2nd call from the provider
    // it would error ("no scripted reply left"). The hit must serve from cache.
    let fake = FakeProvider::builder("fake")
        .reply_with_usage("cached!", 100, 50)
        .build();
    let recorder = fake.recorder();
    let interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(fake));
    let src = r#"
        (llm/cache-clear)
        (llm/with-cache {:ttl 3600}
          (fn () (llm/complete "q") (llm/complete "q")))
        (:total-tokens (llm/session-usage))
    "#;
    let val = interp
        .eval_str_compiled(src)
        .expect("cached run should succeed");
    // One real call = 150 tokens; the cache hit must add 0 (not double to 300).
    assert_eq!(val.as_int(), Some(150), "cache hit must not re-count usage");
    assert_eq!(
        recorder.call_count(),
        1,
        "cache hit must be served without calling the provider"
    );
}

/// A cache hit served from DISK (not the in-memory cache) must charge ZERO usage —
/// identical to the in-memory hit. C3 moved the disk read off the runtime quantum
/// (an offloaded blocking-tier peek); the accounting invariant is unchanged. Run 1
/// populates the on-disk cache with a real call; run 2 starts with an EMPTY in-memory
/// cache (fresh interpreter + `reset_runtime_state`), so the same prompt can only be
/// served from disk.
#[test]
fn disk_cache_hit_charges_zero_usage() {
    // Unique prompt so the on-disk cache key never collides with another test/run.
    let prompt = format!("disk-cache-probe-{}-{}", std::process::id(), line!());

    // Run 1: a real completion (150 tokens) populates the on-disk cache.
    let rec_fake = FakeProvider::builder("fake")
        .model("m")
        .reply_with_usage("cached-on-disk", 100, 50)
        .build();
    {
        let interp = Interpreter::new();
        reset_runtime_state();
        register_test_provider(Box::new(rec_fake));
        let total = interp
            .eval_str_compiled(&format!(
                r#"(llm/with-cache {{:ttl 3600}} (fn () (llm/complete "{prompt}" {{:model "m"}})))
                   (:total-tokens (llm/session-usage))"#
            ))
            .expect("run 1 populates the disk cache");
        assert_eq!(
            total.as_int(),
            Some(150),
            "run 1 charges the real provider call"
        );
    }

    // Run 2: fresh interpreter (empty in-memory cache) + a fake that ERRORS if called.
    // The same prompt must be served from the ON-DISK cache via the offloaded peek,
    // charging ZERO usage and never touching the provider.
    let must_not_call = FakeProvider::builder("fake")
        .model("m")
        .error(sema_llm::types::LlmError::Api {
            status: 500,
            message: "disk cache hit must not call the provider".into(),
        })
        .build();
    let recorder = must_not_call.recorder();
    let interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(must_not_call));
    let result = interp
        .eval_str_compiled(&format!(
            r#"(llm/with-cache {{:ttl 3600}}
                 (fn ()
                   (let ((answer (llm/complete "{prompt}" {{:model "m"}})))
                     (list answer (:total-tokens (llm/session-usage))))))"#
        ))
        .expect("run 2 serves from the on-disk cache");
    let items = result.as_list().expect("list result");
    assert_eq!(
        items[0].as_str(),
        Some("cached-on-disk"),
        "disk cache hit serves the recorded content"
    );
    assert_eq!(
        items[1].as_int(),
        Some(0),
        "disk cache hit charges ZERO usage (no provider call)"
    );
    assert_eq!(
        recorder.call_count(),
        0,
        "disk cache hit must not call the provider"
    );
}

/// Prompt-cache token counts flow through to session/last usage. Providers that
/// surface `cache_read_input_tokens` / `cache_creation_input_tokens` (Anthropic
/// distinctly, OpenAI/Gemini as a subset of prompt tokens) must be visible to
/// Sema code via `:cache-read-tokens` / `:cache-creation-tokens`.
#[test]
fn cache_tokens_flow_to_usage() {
    let fake = FakeProvider::builder("fake")
        .reply_with_cache_usage("first", 100, 20, 0, 80)
        .reply_with_cache_usage("second", 100, 20, 80, 0)
        .build();
    let interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(fake));
    let src = r#"
        (llm/complete "q1")
        (llm/complete "q2")
        [(:cache-read-tokens (llm/session-usage))
         (:cache-creation-tokens (llm/session-usage))
         (:cache-read-tokens (llm/last-usage))
         (:cache-creation-tokens (llm/last-usage))]
    "#;
    let val = interp.eval_str_compiled(src).expect("run should succeed");
    let items = val.as_seq().expect("vector result");
    // Session totals accumulate both calls: read = 0+80, creation = 80+0.
    assert_eq!(items[0].as_int(), Some(80), "session cache-read-tokens");
    assert_eq!(items[1].as_int(), Some(80), "session cache-creation-tokens");
    // Last-usage reflects only the 2nd call (80 read, 0 creation).
    assert_eq!(items[2].as_int(), Some(80), "last cache-read-tokens");
    assert_eq!(items[3].as_int(), Some(0), "last cache-creation-tokens");
}

/// A non-retryable 4xx (e.g. 400) is NOT retried — it fails immediately.
#[test]
fn client_4xx_is_not_retried() {
    let fake = FakeProvider::builder("fake")
        .error(LlmError::Api {
            status: 400,
            message: "bad request".into(),
        })
        .reply("never-reached")
        .build();
    let recorder = fake.recorder();
    let interp = Interpreter::new();
    reset_runtime_state();
    set_retry_base_ms(0);
    register_test_provider(Box::new(fake));
    let result = interp.eval_str_compiled(r#"(llm/complete "hi")"#);
    assert!(result.is_err(), "a 400 must not be retried");
    assert_eq!(recorder.call_count(), 1, "no retry on a 4xx");
}

/// Regression guard for the sema-llm eval-callback consolidation
/// (docs/plans/2026-06-22-unify-sema-llm-eval-callback.md): a tool handler that
/// uses real special forms (`let`/`if`/`cond`/`string-append`) and a `set!`
/// side effect on an outer binding must run correctly through whatever evaluator
/// path the agent loop dispatches the handler on. Pins behavior across the
/// migration from the bespoke `call_value_fn` to `sema_core::call_callback`.
#[test]
fn tool_handler_runs_full_evaluator_with_side_effects() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("c1", "classify", serde_json::json!({"n": 7}))
        .reply("done")
        .build();

    let src = r#"
        (define hits 0)
        (deftool classify
          "Classify a number"
          {:n {:type :number}}
          (lambda (n)
            (set! hits (+ hits 1))
            (let ((label (cond ((< n 0) "neg") ((= n 0) "zero") (else "pos"))))
              (if (> n 5) (string-append label "-big") label))))

        (defagent bot {:model "fake-model" :tools [classify] :max-turns 5})
        (agent/run bot "classify 7")
        hits
    "#;

    let (result, recorder) = eval_with_fake(src, fake);
    let val = result.expect("agent/run with a computing tool handler should succeed");
    // The handler's `set!` on the outer `hits` was observed exactly once — proving
    // the handler ran on the full evaluator (let/if/cond all evaluated) and its
    // mutation propagated out through the callback path.
    assert_eq!(
        val.as_int(),
        Some(1),
        "tool handler's set! on an outer binding must persist"
    );
    assert_eq!(recorder.call_count(), 2, "tool call round + final answer");
}

/// CORE-2 mid-agent-loop reclamation (`docs/plans/2026-07-02-core2-gc.md`
/// §5.2): a long agent run must reclaim BETWEEN tool turns, not only when
/// the whole eval returns. Turn 1's handler builds 3700 garbage
/// recursive-closure cycles; the closure births cross the registry-growth
/// threshold inside the handler, so the data-birth trigger
/// (`register_candidate`) severs the cycles and prunes the dead entries
/// mid-turn. The turn-boundary `maybe_collect` stays a
/// threshold-gated backstop that the growth policy keeps quiescent here
/// (registry-at-rest never exceeds the threshold once births self-collect).
/// Turn 2's handler observes the outcome as its FIRST action: bounded
/// registry, a real prune, and an explicit collect that finds no garbage
/// cycle left. Message correlation must be unchanged by passes running
/// inside a tool handler. Deterministic — no timing; the fake scripts
/// every round.
#[test]
fn agent_turn_boundary_collects_between_tool_turns() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("call_1", "churn", serde_json::json!({"x": "one"}))
        .tool_call("call_2", "churn", serde_json::json!({"x": "two"}))
        .reply("all done")
        .build();

    let src = r#"
        (define turn 0)
        (define probe nil)
        (define leftover nil)
        (define (mk-cycle k)
          (define (r n) (if (<= n 0) k (r (- n 1))))
          r)
        (define (spin i)
          (if (<= i 0) nil (begin (mk-cycle i) (spin (- i 1)))))
        (deftool churn "Churn the heap" {:x {:type :string}}
          (lambda (x)
            (set! turn (+ turn 1))
            (if (= turn 1)
                (begin (spin 3700) "turn-1 done")
                (begin (set! probe (gc/stats))
                       (set! leftover (gc/collect))
                       "turn-2 done"))))
        (defagent bot {:model "fake-model" :tools [churn] :max-turns 5})
        (define answer (agent/run bot "go"))
        (list answer
              (< (:registry-size probe) 1024)
              (>= (:pruned probe) 900)
              (:collected leftover))
    "#;

    let (result, recorder) = eval_with_fake(src, fake);
    let val = result.expect("agent run with a churning tool handler should complete");
    let items = val.as_seq().expect("result list");
    // The loop completed correctly across the collections...
    assert_eq!(items[0].as_str(), Some("all done"));
    // ...and turn 2 observed the mid-turn passes: registry bounded well
    // under the churn count, the last pass really pruned a dead batch, and
    // the 3700 garbage cycles were already severed before turn 2 started
    // (the explicit collect has nothing left to reclaim).
    assert_eq!(
        items[1],
        Value::bool(true),
        "registry must be pruned before turn 2 (probe below 1024)"
    );
    assert_eq!(
        items[2],
        Value::bool(true),
        "the last mid-turn pass must have pruned a dead-entry batch"
    );
    assert_eq!(
        items[3],
        Value::int(0),
        "all garbage cycles must be reclaimed before turn 2's explicit collect"
    );

    // Zero behavior change to messages/correlation: 3 provider rounds, each
    // tool round echoed the assistant tool_calls turn and fed back a
    // correlated tool result.
    let reqs = recorder.requests();
    assert_eq!(reqs.len(), 3, "two tool rounds + the final answer");
    let round2 = &reqs[1];
    assert!(
        round2
            .messages
            .iter()
            .any(|m| m.role == "assistant" && !m.tool_calls.is_empty()),
        "round 2 must echo the assistant's tool_calls"
    );
    assert!(
        round2
            .messages
            .iter()
            .any(|m| m.tool_call_id.as_deref() == Some("call_1")),
        "round 2 must include the tool result correlated to call_1"
    );
    let round3 = &reqs[2];
    assert!(
        round3
            .messages
            .iter()
            .any(|m| m.tool_call_id.as_deref() == Some("call_2")),
        "round 3 must include the tool result correlated to call_2"
    );
    assert!(
        round3.messages.len() > round2.messages.len(),
        "history must keep growing across turns"
    );
}

#[test]
fn rerank_reorders_documents_by_relevance() {
    // Three candidates; the fake scripts a reordering: doc index 2 most relevant,
    // then 0, then 1 — each with a descending relevance score.
    let fake = FakeProvider::builder("fake")
        .model("rerank-test")
        .rerank(&[(2, 0.91), (0, 0.42), (1, 0.10)])
        .build();
    let src = r#"
        (llm/rerank "how do I read a file?"
          (list "vectors are cool" "unrelated trivia" "use file/read to read a file")
          {:top-k 3})
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    let val = result.expect("llm/rerank should succeed");
    let items = val.as_seq().expect("rerank returns a list");
    assert_eq!(items.len(), 3);

    // Top result is the original index 2 (the actually-relevant doc), with its score.
    let top = items[0].as_map_rc().expect("result is a map");
    assert_eq!(
        top.get(&Value::keyword("index")).and_then(|v| v.as_int()),
        Some(2)
    );
    assert_eq!(
        top.get(&Value::keyword("document"))
            .and_then(|v| v.as_str()),
        Some("use file/read to read a file")
    );
    let score = top
        .get(&Value::keyword("score"))
        .and_then(|v| v.as_float())
        .unwrap();
    assert!((score - 0.91).abs() < 1e-9);

    // The runtime forwarded the canonical request: query + all three documents + top_k.
    let reqs = recorder.reranks();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].query, "how do I read a file?");
    assert_eq!(reqs[0].documents.len(), 3);
    assert_eq!(reqs[0].top_k, Some(3));
}

#[test]
fn timeout_option_threads_into_the_request() {
    // The per-call :timeout (ms) must reach the canonical ChatRequest the provider sees.
    let fake = FakeProvider::builder("fake").model("m").reply("ok").build();
    let (result, recorder) =
        eval_with_fake(r#"(llm/complete "hi" {:model "m" :timeout 7500})"#, fake);
    result.expect("complete should succeed");
    let reqs = recorder.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].timeout_ms, Some(7500));
}

#[test]
fn no_timeout_option_leaves_request_default() {
    let fake = FakeProvider::builder("fake").model("m").reply("ok").build();
    let (result, recorder) = eval_with_fake(r#"(llm/complete "hi" {:model "m"})"#, fake);
    result.expect("complete should succeed");
    assert_eq!(recorder.requests()[0].timeout_ms, None);
}

/// SPIKE (4.3): what does `llm/stream` actually do when the provider fails MID-stream,
/// after some chunks were already delivered to the callback? Established empirically:
/// the partial chunks ARE delivered, the error IS surfaced (catchable), and there is
/// NO auto-retry (one provider call). This is why mid-stream retry can't transparently
/// "solve" streaming failure — a retry would re-deliver the already-emitted chunks.
#[test]
fn spike_mid_stream_failure_behaviour() {
    use sema_llm::types::LlmError;
    let fake = FakeProvider::builder("fake")
        .model("m")
        .stream_then_error(
            &["Hello ", "wor"],
            LlmError::Http("connection reset by peer".to_string()),
        )
        .build();

    let src = r#"
        (define received "")
        (define errored #f)
        (try
          (llm/stream "p" (lambda (c) (set! received (string-append received c))) {:model "m"})
          (catch e (set! errored #t)))
        (list received errored)
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    let val = result.expect("the try/catch should yield a value, not propagate");
    let items = val.as_seq().expect("returns (received errored)");

    // (1) The partial chunks emitted BEFORE the failure were delivered to the callback.
    assert_eq!(
        items[0].as_str(),
        Some("Hello wor"),
        "partial chunks must reach the callback before the mid-stream error"
    );
    // (2) The mid-stream failure surfaced as a catchable error.
    assert_eq!(items[1], Value::bool(true), "the error must surface");
    // (3) No automatic retry — exactly one provider call (a retry would duplicate output).
    assert_eq!(
        recorder.requests().len(),
        1,
        "no auto-retry on a mid-stream failure (a retry would re-emit the partial)"
    );
}

#[test]
fn stream_budget_pre_gate_blocks_at_open() {
    // :on-stream :pre-gate makes llm/stream refuse to open once the budget is spent.
    let fake = FakeProvider::builder("fake")
        .model("costly")
        .reply_with_usage("spent", 1000, 1000) // first complete spends $2
        .stream(&["must ", "not ", "run"])
        .build();
    let src = r#"
        (llm/set-pricing "costly" 1000.0 1000.0)   ; $2 at 1000 in + 1000 out
        (define out "")
        (llm/with-budget {:max-cost-usd 0.5 :on-stream :pre-gate}
          (fn ()
            (try (llm/complete "spend" {:model "costly"}) (catch e nil))
            (try (llm/stream "p" (lambda (c) (set! out (string-append out c))) {:model "costly"})
                 (catch e (set! out "BLOCKED")))))
        out
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    assert_eq!(result.expect("eval ok").as_str(), Some("BLOCKED"));
    assert_eq!(
        recorder.requests().len(),
        1,
        "blocked stream must not reach the provider"
    );
}

#[test]
fn stream_default_does_not_pre_gate_budget() {
    // Without :on-stream :pre-gate, an over-budget stream still OPENS and emits chunks
    // (the callback fires); only the post-call usage check enforces the cap afterward.
    // Pre-gate's difference is that the callback never fires (blocked at open).
    let fake = FakeProvider::builder("fake")
        .model("costly")
        .reply_with_usage("spent", 1000, 1000)
        .stream(&["ran"])
        .build();
    let src = r#"
        (llm/set-pricing "costly" 1000.0 1000.0)
        (define got-chunk #f)
        (llm/with-budget {:max-cost-usd 0.5}
          (fn ()
            (try (llm/complete "spend" {:model "costly"}) (catch e nil))
            (try (llm/stream "p" (lambda (c) (set! got-chunk #t)) {:model "costly"})
                 (catch e nil))))
        got-chunk
    "#;
    let (result, _r) = eval_with_fake(src, fake);
    assert_eq!(
        result.expect("eval ok"),
        Value::bool(true),
        "default: stream opens and the callback fires even when over budget (no pre-gate)"
    );
}

fn eval_with_two(
    src: &str,
    p1: FakeProvider,
    p2: FakeProvider,
) -> Result<Value, sema_core::SemaError> {
    let interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(p1));
    register_test_provider(Box::new(p2));
    interp.eval_str_compiled(src)
}

#[test]
fn stream_fails_over_at_open() {
    // p1 errors before any chunk → fall over to p2, which streams.
    use sema_llm::types::LlmError;
    let p1 = FakeProvider::builder("p1")
        .model("m")
        .error(LlmError::Http("p1 is down".to_string()))
        .build();
    let p2 = FakeProvider::builder("p2")
        .model("m")
        .stream(&["hello ", "world"])
        .build();
    let src = r#"
        (define out "")
        (llm/with-fallback [:p1 :p2]
          (fn () (llm/stream "p" (lambda (c) (set! out (string-append out c))))))
        out
    "#;
    let val = eval_with_two(src, p1, p2).expect("fallback stream should succeed");
    assert_eq!(
        val.as_str(),
        Some("hello world"),
        "must fail over to p2 at open"
    );
}

#[test]
fn stream_does_not_fail_over_mid_stream() {
    // p1 emits a partial chunk THEN errors → surface, do NOT fall over (would duplicate).
    use sema_llm::types::LlmError;
    let p1 = FakeProvider::builder("p1")
        .model("m")
        .stream_then_error(
            &["partial"],
            LlmError::Http("dropped mid-stream".to_string()),
        )
        .build();
    let p2 = FakeProvider::builder("p2")
        .model("m")
        .stream(&["FULL"])
        .build();
    let src = r#"
        (define out "")
        (define errored #f)
        (llm/with-fallback [:p1 :p2]
          (fn ()
            (try (llm/stream "p" (lambda (c) (set! out (string-append out c))))
                 (catch e (set! errored #t)))))
        (list out errored)
    "#;
    let val = eval_with_two(src, p1, p2).expect("eval ok");
    let items = val.as_seq().unwrap();
    assert_eq!(
        items[0].as_str(),
        Some("partial"),
        "partial kept; p2's FULL must NOT appear"
    );
    assert_eq!(
        items[1],
        Value::bool(true),
        "mid-stream error surfaces (no silent failover)"
    );
}

// ---------------------------------------------------------------------------
// Conversation usage accounting (issue #12 correctness fix): conversation/say
// folds each turn's real usage into the conversation, and conversation/cost
// reports the billed sum.
// ---------------------------------------------------------------------------

#[test]
fn conversation_say_accumulates_real_usage_and_cost() {
    // Two turns, explicit token usage; a custom price for the fake's model so cost
    // is a known figure: per turn 100*$1/M + 20*$2/M = 0.00014, doubled = 0.00028.
    let fake = FakeProvider::builder("fake-priced")
        .model("fake-priced")
        .reply_with_usage("first", 100, 20)
        .reply_with_usage("second", 100, 20)
        .build();
    let src = r#"
        (llm/set-pricing "fake-priced" 1.0 2.0)
        (let* ((c0 (conversation/new {:model "fake-priced"}))
               (c1 (conversation/say c0 "hi"))
               (c2 (conversation/say c1 "again"))
               (stats (conversation/stats c2)))
          (and (= (:prompt (:tokens stats)) 200)
               (= (:completion (:tokens stats)) 40)
               (= (:total (:tokens stats)) 240)
               (> (conversation/cost c2) 0.00027)
               (< (conversation/cost c2) 0.00029)))"#;
    let (result, _rec) = eval_with_fake(src, fake);
    let val = result.expect("conversation/say should accumulate usage");
    assert_eq!(
        val,
        Value::bool(true),
        "tokens accumulate across turns and cost equals the billed sum"
    );
}

#[test]
fn conversation_cost_is_nil_without_known_pricing() {
    // A model with no price: usage still accumulates (tokens), but cost stays nil —
    // conversation/cost must NOT fall back to estimation.
    let fake = FakeProvider::builder("unpriced")
        .model("unpriced-model")
        .reply_with_usage("hello", 10, 5)
        .build();
    let src = r#"
        (let* ((c0 (conversation/new {:model "unpriced-model"}))
               (c1 (conversation/say c0 "hi")))
          (and (nil? (conversation/cost c1))
               (= (:total (:tokens (conversation/stats c1))) 15)))"#;
    let (result, _rec) = eval_with_fake(src, fake);
    let val = result.expect("conversation/say should still run without pricing");
    assert_eq!(
        val,
        Value::bool(true),
        "cost is nil (no estimation) while tokens still accumulate"
    );
}

// ── agent/run :on-text streaming (the Sema Coder TUI needs live token deltas) ──

/// `agent/run` with `:on-text` streams the assistant reply as deltas, in order,
/// and the final `:response` equals their concatenation.
#[test]
fn agent_run_on_text_streams_deltas_in_order() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .stream(&["Hel", "lo, ", "world"])
        .build();

    let src = r#"
        (defagent bot {:model "fake-model"})
        (define trace "")
        (let ((r (agent/run bot "hi"
                   {:on-text (lambda (c) (set! trace (string-append trace c "|")))})))
          (list (:response r) trace))
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    let val = result.expect("agent/run with :on-text should complete");
    let items = val.as_seq().expect("list result");
    assert_eq!(items[0].as_str(), Some("Hello, world"), "final response");
    assert_eq!(
        items[1].as_str(),
        Some("Hel|lo, |world|"),
        "deltas must arrive in order, as separate chunks"
    );
    assert_eq!(recorder.call_count(), 1);
}

/// Streaming must survive a tool round: round 1 issues a tool call (no visible
/// text), round 2 streams the final answer. Tool-result correlation is unchanged
/// — the second request carries the tool result — and only round 2's text streams.
#[test]
fn agent_run_on_text_streams_after_a_tool_round() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("call_1", "calc", serde_json::json!({"x": 2}))
        .stream(&["The ", "answer ", "is 4"])
        .build();

    let src = r#"
        (deftool calc "double a number" {:x {:type :number :description "n"}}
          (lambda (x) "4"))
        (defagent bot {:model "fake-model" :tools [calc] :max-turns 5})
        (define trace "")
        (let ((r (agent/run bot "double 2"
                   {:on-text (lambda (c)
                               (when (> (string/length c) 0)
                                 (set! trace (string-append trace c "|"))))})))
          (list (:response r) trace))
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    let val = result.expect("agent/run streaming through a tool round should complete");
    let items = val.as_seq().expect("list result");
    assert_eq!(items[0].as_str(), Some("The answer is 4"), "final response");
    assert_eq!(
        items[1].as_str(),
        Some("The |answer |is 4|"),
        "only round 2's text streams, in order"
    );
    assert_eq!(
        recorder.call_count(),
        2,
        "two provider calls: tool round + reply"
    );
}

/// Regression: multi-turn tool history must round-trip. Turn 1 calls a tool; we
/// feed its `:messages` back into turn 2. The re-sent history has to keep the
/// assistant `tool_calls` turn AND the tool-result's `tool_call_id`, or providers
/// reject it (e.g. Anthropic 400: `tool_use_id` empty). This once broke every
/// multi-turn agent conversation that used a tool.
#[test]
fn agent_run_preserves_tool_correlation_across_turns() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("call_abc", "calc", serde_json::json!({"x": 2})) // turn 1, round 1
        .reply("four") // turn 1, round 2 (final)
        .reply("done") // turn 2, round 1 (final)
        .build();

    let src = r#"
        (deftool calc "double a number" {:x {:type :number :description "n"}}
          (lambda (x) "4"))
        (defagent bot {:model "fake-model" :tools [calc] :max-turns 5})
        (define hist (:messages (agent/run bot "double 2" {:messages '()})))
        (:response (agent/run bot "and again" {:messages hist}))
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    result.expect("two turns with a tool round should complete");

    // Turn 2's request is the last one recorded; it carries turn 1's history.
    let reqs = recorder.requests();
    let last = reqs.last().expect("a turn-2 request");
    assert!(
        last.messages
            .iter()
            .any(|m| m.role == "assistant" && !m.tool_calls.is_empty()),
        "re-sent history must keep the assistant tool_calls turn"
    );
    let tool_msg = last
        .messages
        .iter()
        .find(|m| m.role == "tool")
        .expect("re-sent history must contain the tool-result message");
    assert_eq!(
        tool_msg.tool_call_id.as_deref(),
        Some("call_abc"),
        "the re-sent tool result must keep its tool_call_id"
    );
    assert_eq!(
        tool_msg.tool_name.as_deref(),
        Some("calc"),
        "the re-sent tool result must keep its tool name"
    );
}

/// Accounting invariant (AGENTS.md, C4): a cancelled/discarded completion charges
/// NOTHING. A native sync-only completion is IN FLIGHT on the blocking tier (`chat_delay`
/// keeps the worker busy); a sibling cancels the parked task before the worker returns.
/// `track_usage` runs only in the VM-thread finalizer on resume, and a cancelled task
/// never resumes — so session usage stays zero even after the orphaned worker finishes.
#[test]
fn cancelled_inflight_completion_charges_nothing() {
    let fake = FakeProvider::builder("fake")
        .model("fake-chat")
        .chat_delay(200)
        .reply_with_usage("late", 1000, 500)
        .build();
    let recorder = fake.recorder();
    let interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(fake));

    let value = interp
        .eval_str_compiled(
            r#"
            (define pending (async/spawn (fn () (llm/complete "in-flight"))))
            (async/spawn (fn () (sleep 20) (async/cancel pending)))
            (define outcome (try (async/await pending) (catch e :cancelled)))
            ;; Wait past the provider's in-flight delay so the orphaned worker has
            ;; certainly finished — its discarded result must STILL not be charged.
            (sleep 300)
            (list outcome
                  (:total-tokens (llm/session-usage))
                  (:cost-usd (llm/session-usage)))
            "#,
        )
        .expect("in-flight completion is cancellable");

    let items = value.as_list().expect("cancel outcome + usage");
    assert_eq!(items[0], Value::keyword("cancelled"));
    assert_eq!(
        items[1].as_int(),
        Some(0),
        "a cancelled in-flight completion must charge no tokens"
    );
    assert_eq!(
        items[2].as_float(),
        Some(0.0),
        "a cancelled in-flight completion must charge no cost"
    );
    assert_eq!(
        recorder.call_count(),
        1,
        "the provider was dispatched exactly once (its result discarded)"
    );
}

/// A sync-only provider (no `complete_future` — only a blocking `complete()`) is offloaded
/// under a bounded per-job deadline resolved pre-dispatch from `:timeout` (C4). A blocking
/// call that outlives the deadline is abandoned promptly with an error rather than parking
/// the task for the whole call: the deadline is a real bound, and the orphaned worker is a
/// best-effort quarantine (its result is discarded, never charged). Without the deadline
/// the call would return the provider's late reply after the full 2s `chat_delay`.
#[test]
fn sync_only_provider_offload_enforces_a_deadline() {
    let fake = FakeProvider::builder("fake")
        .model("fake-chat")
        .chat_delay(2000)
        .reply_with_usage("too-late", 1000, 500)
        .build();
    let interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(fake));

    let started = std::time::Instant::now();
    let value = interp
        .eval_str_compiled(
            r#"
            (try (llm/complete "slow" {:timeout 60}) (catch e :deadline))
            "#,
        )
        .expect("a sync-only completion is bounded by its deadline");
    let elapsed = started.elapsed();

    assert_eq!(
        value,
        Value::keyword("deadline"),
        "the bounded deadline must fire instead of returning the late reply"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(1500),
        "the deadline (60ms) must settle the call well before the 2s chat delay; got {elapsed:?}"
    );
    // The abandoned completion never reaches the finalizer, so nothing is charged.
    let usage = interp
        .eval_str_compiled(r#"(:total-tokens (llm/session-usage))"#)
        .expect("session usage is readable");
    assert_eq!(
        usage.as_int(),
        Some(0),
        "a deadline-abandoned completion must charge nothing"
    );
}

// ── Response origin accounting: provider / cache hit / cassette replay ──────
//
// Each result origin has one charge rule (`sema_llm::builtins` `billable_usage`):
// a provider call charges the usage it reported, a cache hit charges zero, and a
// cassette replay charges the usage stored on the tape. These tests check the rule
// on the runtime `llm/complete` and `llm/stream` paths, inside a spawned task and a
// nested `llm/with-budget`, and on the host (synchronous) `llm/complete` path.

/// A prompt no other test or earlier run uses, so the on-disk response cache never
/// serves it before the first call.
fn origin_unique_prompt(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("origin-{tag}-{}-{nanos}", std::process::id())
}

/// Record one `reply_with_usage` completion (or stream) onto a fresh tape.
fn origin_record_tape(tag: &str, prompt: &str, stream: bool) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("sema-origin-{}-{tag}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let fake = FakeProvider::builder("fake")
        .model("m")
        .reply_with_usage("recorded", 111, 222)
        .build();
    let call = if stream {
        format!(r#"(llm/stream "{prompt}" (fn (c) nil) {{:model "m"}})"#)
    } else {
        format!(r#"(llm/complete "{prompt}" {{:model "m"}})"#)
    };
    let (result, recorder) = eval_with_fake(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :record}} (fn () {call}))"#,
            crate::common::sema_path(&path)
        ),
        fake,
    );
    result.expect("record run succeeds");
    assert_eq!(
        recorder.call_count(),
        1,
        "the record run calls the provider"
    );
    path
}

/// A fake that fails the test's eval if it is called.
fn origin_must_not_call() -> FakeProvider {
    FakeProvider::builder("fake")
        .model("m")
        .error(LlmError::Api {
            status: 500,
            message: "this result must not come from the provider".into(),
        })
        .build()
}

/// Read `[result, inner-tokens-spent, outer-tokens-spent, session-total-tokens]`.
fn origin_tokens(value: &Value) -> (Option<String>, Vec<Option<i64>>) {
    let items = value.as_seq().expect("vector result");
    (
        items[0].as_str().map(String::from),
        items[1..].iter().map(Value::as_int).collect(),
    )
}

#[test]
fn provider_and_cache_hit_charge_by_origin_in_task_and_nested_budget() {
    let prompt = origin_unique_prompt("complete-cache");
    let fake = FakeProvider::builder("fake")
        .model("m")
        .reply_with_usage("live", 100, 50)
        .build();
    let src = format!(
        r#"
        (llm/set-pricing "m" 1.0 1.0)
        (llm/with-budget {{:max-tokens 100000 :max-cost-usd 100.0}}
          (fn ()
            (llm/with-budget {{:max-tokens 10000 :max-cost-usd 10.0}}
              (fn ()
                (llm/with-cache {{:ttl 3600}}
                  (fn ()
                    (let ((live (async/await (async/spawn (fn () (llm/complete "{prompt}" {{:model "m"}})))))
                          (after-live (llm/budget-remaining))
                          (hit (async/await (async/spawn (fn () (llm/complete "{prompt}" {{:model "m"}})))))
                          (after-hit (llm/budget-remaining)))
                      [live hit
                       (:tokens-spent after-live) (:tokens-spent after-hit)
                       (:spent after-live) (:spent after-hit)
                       (:total-tokens (llm/session-usage))
                       (:cost-usd (llm/session-usage))
                       (:hits (llm/cache-stats))])))))))
        "#
    );
    let (result, recorder) = eval_with_fake(&src, fake);
    let value = result.expect("provider call then cache hit succeed");
    let items = value.as_seq().expect("vector result");
    assert_eq!(items[0].as_str(), Some("live"));
    assert_eq!(
        items[1].as_str(),
        Some("live"),
        "the cache serves the same text"
    );
    assert_eq!(
        items[2].as_int(),
        Some(150),
        "provider call charges actual tokens"
    );
    assert_eq!(
        items[3].as_int(),
        Some(150),
        "cache hit adds no budget tokens"
    );
    let spent_live = items[4]
        .as_float()
        .expect("cost spent after the provider call");
    assert!(spent_live > 0.0, "provider call charges cost to the budget");
    assert_eq!(
        items[5].as_float(),
        Some(spent_live),
        "cache hit adds no budget cost"
    );
    assert_eq!(
        items[6].as_int(),
        Some(150),
        "session tokens count only the provider call"
    );
    assert_eq!(
        items[7].as_float(),
        Some(spent_live),
        "session cost counts only the provider call"
    );
    assert_eq!(items[8].as_int(), Some(1), "the second call is a cache hit");
    assert_eq!(
        recorder.call_count(),
        1,
        "the cache hit makes no provider call"
    );
}

#[test]
fn complete_cassette_replay_charges_recorded_usage_in_task_and_nested_budget() {
    let prompt = origin_unique_prompt("complete-replay");
    let path = origin_record_tape("complete-replay", &prompt, false);
    let src = format!(
        r#"
        (llm/with-cassette "{}" {{:mode :replay}}
          (fn ()
            (llm/with-budget {{:max-tokens 100000}}
              (fn ()
                (let ((outer-before (:tokens-spent (llm/budget-remaining))))
                  (llm/with-budget {{:max-tokens 10000}}
                    (fn ()
                      (let ((text (async/await (async/spawn (fn () (llm/complete "{prompt}" {{:model "m"}}))))))
                        [text
                         (:tokens-spent (llm/budget-remaining))
                         outer-before
                         (:total-tokens (llm/session-usage))]))))))))
        "#,
        crate::common::sema_path(&path)
    );
    let (result, recorder) = eval_with_fake(&src, origin_must_not_call());
    let (text, tokens) = origin_tokens(&result.expect("replay succeeds"));
    assert_eq!(text.as_deref(), Some("recorded"));
    assert_eq!(
        tokens,
        vec![Some(333), Some(0), Some(333)],
        "replay charges the recorded 111+222 tokens to the inner budget and the session"
    );
    assert_eq!(recorder.call_count(), 0, "replay makes no provider call");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn stream_provider_charges_actual_usage_in_task_and_nested_budget() {
    let fake = FakeProvider::builder("fake")
        .model("m")
        .reply_with_usage("streamed", 70, 30)
        .build();
    let src = r#"
        (llm/with-budget {:max-tokens 100000}
          (fn ()
            (llm/with-budget {:max-tokens 10000}
              (fn ()
                (let ((text (async/await (async/spawn (fn () (llm/stream "s" (fn (c) nil) {:model "m"}))))))
                  [text
                   (:tokens-spent (llm/budget-remaining))
                   (:total-tokens (llm/session-usage))])))))
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    let (text, tokens) = origin_tokens(&result.expect("stream succeeds"));
    assert_eq!(text.as_deref(), Some("streamed"));
    assert_eq!(
        tokens,
        vec![Some(100), Some(100)],
        "a provider stream charges its actual 70+30 tokens"
    );
    assert_eq!(recorder.call_count(), 1);
}

#[test]
fn stream_cassette_replay_charges_recorded_usage_in_task_and_nested_budget() {
    let prompt = origin_unique_prompt("stream-replay");
    let path = origin_record_tape("stream-replay", &prompt, true);
    let src = format!(
        r#"
        (define out "")
        (llm/with-cassette "{}" {{:mode :replay}}
          (fn ()
            (llm/with-budget {{:max-tokens 100000}}
              (fn ()
                (llm/with-budget {{:max-tokens 10000}}
                  (fn ()
                    (async/await (async/spawn (fn ()
                      (llm/stream "{prompt}" (fn (c) (set! out (string-append out c))) {{:model "m"}}))))
                    [out
                     (:tokens-spent (llm/budget-remaining))
                     (:total-tokens (llm/session-usage))]))))))
        "#,
        crate::common::sema_path(&path)
    );
    let (result, recorder) = eval_with_fake(&src, origin_must_not_call());
    let (text, tokens) = origin_tokens(&result.expect("stream replay succeeds"));
    assert_eq!(text.as_deref(), Some("recorded"));
    assert_eq!(
        tokens,
        vec![Some(333), Some(333)],
        "a replayed stream charges the recorded 111+222 tokens"
    );
    assert_eq!(recorder.call_count(), 0, "replay makes no provider call");
    let _ = std::fs::remove_file(&path);
}

/// Host (synchronous) `llm/complete` path: `do_complete` outside a runtime quantum,
/// reached by calling a Sema function from Rust with `call_callback`. The cassette
/// is the ambient one (`install_cassette`, as `SEMA_LLM_CASSETTE` installs it), so
/// it stays active inside `llm/with-cache` (`llm/with-cassette` turns the cache
/// off for its extent). A cassette replay is charged its recorded usage and is NOT
/// written to the response cache: only a provider result is cached, as on the
/// runtime path. A provider result is cached, and the later hit charges zero.
#[test]
fn host_complete_charges_by_origin_and_caches_only_provider_results() {
    let replay_prompt = origin_unique_prompt("host-replay");
    let path = origin_record_tape("host-replay", &replay_prompt, false);
    let live_prompt = origin_unique_prompt("host-live");

    let interp = Interpreter::new();
    reset_runtime_state();
    let fake = FakeProvider::builder("fake")
        .model("m")
        .reply_with_usage("live", 100, 50)
        .build();
    let recorder = fake.recorder();
    register_test_provider(Box::new(fake));
    let body = interp
        .eval_str_compiled(&format!(
            r#"
            (fn ()
              (llm/with-budget {{:max-tokens 100000}}
                (fn ()
                  (llm/with-cache {{:ttl 3600}}
                    (fn ()
                      (let ((replayed (llm/complete "{replay_prompt}" {{:model "m"}}))
                            (after-replay (:tokens-spent (llm/budget-remaining)))
                            (size-after-replay (:size (llm/cache-stats)))
                            (live (llm/complete "{live_prompt}" {{:model "m"}}))
                            (after-live (:tokens-spent (llm/budget-remaining)))
                            (size-after-live (:size (llm/cache-stats)))
                            (hit (llm/complete "{live_prompt}" {{:model "m"}}))
                            (after-hit (:tokens-spent (llm/budget-remaining))))
                        [replayed after-replay size-after-replay
                         live after-live size-after-live
                         hit after-hit (:total-tokens (llm/session-usage))]))))))
            "#
        ))
        .expect("compile host body");
    // Replay mode serves the recorded prompt; any other prompt is a hard miss, so
    // the live prompt uses :auto (record on miss) instead.
    sema_llm::builtins::install_cassette(sema_llm::cassette::Cassette::load(
        path.clone(),
        sema_llm::cassette::CassetteMode::Auto,
    ));
    let value = sema_core::call_callback(&interp.ctx, &body, &[]).expect("host run succeeds");
    let items = value.as_seq().expect("vector result");
    assert_eq!(items[0].as_str(), Some("recorded"));
    assert_eq!(
        items[1].as_int(),
        Some(333),
        "replay charges the recorded tokens"
    );
    assert_eq!(
        items[2].as_int(),
        Some(0),
        "a cassette replay is not cached"
    );
    assert_eq!(items[3].as_str(), Some("live"));
    assert_eq!(
        items[4].as_int(),
        Some(483),
        "provider call charges actual tokens"
    );
    assert_eq!(items[5].as_int(), Some(1), "a provider result is cached");
    assert_eq!(items[6].as_str(), Some("live"));
    assert_eq!(items[7].as_int(), Some(483), "cache hit charges zero");
    assert_eq!(items[8].as_int(), Some(483));
    assert_eq!(
        recorder.call_count(),
        1,
        "only the live call reaches the provider"
    );
    drop(sema_llm::builtins::take_cassette());
    let _ = std::fs::remove_file(&path);
}

// ── Accounting follow-ups: budget over limit, zero usage, batch pricing ──────

#[test]
fn a_cache_hit_is_served_after_the_budget_is_exceeded() {
    let prompt = origin_unique_prompt("budget-over-cache");
    let fake = FakeProvider::builder("fake")
        .model("m")
        .reply_with_usage("live", 100, 50)
        .build();
    let src = format!(
        r#"
        (llm/with-budget {{:max-tokens 100}}
          (fn ()
            (llm/with-cache {{:ttl 3600}}
              (fn ()
                (let ((first (try (llm/complete "{prompt}" {{:model "m"}})
                               (catch e "over budget")))
                      (hit (try (llm/complete "{prompt}" {{:model "m"}})
                             (catch e "over budget"))))
                  [first hit (:hits (llm/cache-stats))])))))
        "#
    );
    let (result, recorder) = eval_with_fake(&src, fake);
    let value = result.expect("both calls return");
    let items = value.as_seq().expect("vector result");
    assert_eq!(
        items[0].as_str(),
        Some("over budget"),
        "150 tokens exceed the 100-token budget"
    );
    assert_eq!(
        items[1].as_str(),
        Some("live"),
        "the cache hit spends nothing, so the exceeded budget does not fail it"
    );
    assert_eq!(items[2].as_int(), Some(1));
    assert_eq!(recorder.call_count(), 1, "the hit makes no provider call");
}

#[test]
fn agent_run_counts_a_zero_usage_provider_round_as_a_call() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .reply_with_usage("done", 0, 0)
        .build();
    let src = r#"
        (defagent quiet-bot {:model "fake-model" :max-turns 2})
        (:calls (:usage (agent/run quiet-bot "hi" {})))
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    assert_eq!(recorder.call_count(), 1);
    assert_eq!(
        result.expect("agent/run completes").as_int(),
        Some(1),
        "a provider round that reports zero tokens is still a call"
    );
}

/// `Qwen/Qwen3.5-9B` costs $0.10/M input tokens at the canonical price and
/// $0.17/M as served by `togetherai` (`pricing-data.json`).
fn togetherai_batch_fake() -> FakeProvider {
    FakeProvider::builder("togetherai")
        .model("Qwen/Qwen3.5-9B")
        .reply_with_usage("a", 1_000_000, 0)
        .reply_with_usage("b", 1_000_000, 0)
        .build()
}

const BATCH_COST_SRC: &str = r#"
    (begin
      (llm/batch ["p1" "p2"] {:model "Qwen/Qwen3.5-9B"})
      (:cost-usd (llm/session-usage)))
"#;

#[test]
fn runtime_llm_batch_prices_each_result_as_served_by_the_batch_provider() {
    let (result, recorder) = eval_with_fake(BATCH_COST_SRC, togetherai_batch_fake());
    let cost = result.expect("batch succeeds").as_float().expect("cost");
    assert_eq!(recorder.call_count(), 2);
    assert!(
        (cost - 0.34).abs() < 1e-9,
        "two results at the togetherai price ($0.17 each), got {cost}"
    );
}

#[test]
fn host_llm_batch_prices_each_result_as_served_by_the_batch_provider() {
    let interp = Interpreter::new();
    reset_runtime_state();
    let fake = togetherai_batch_fake();
    let recorder = fake.recorder();
    register_test_provider(Box::new(fake));
    let body = interp
        .eval_str_compiled(&format!("(fn () {BATCH_COST_SRC})"))
        .expect("compile host body");
    let value = sema_core::call_callback(&interp.ctx, &body, &[]).expect("host batch succeeds");
    let cost = value.as_float().expect("cost");
    assert_eq!(recorder.call_count(), 2);
    assert!(
        (cost - 0.34).abs() < 1e-9,
        "two results at the togetherai price ($0.17 each), got {cost}"
    );
}

// ── Issue #206: max-tokens defaults, agent config, stop-reason, truncation ────

#[test]
fn agent_run_defaults_max_tokens_to_none_and_honors_overrides() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .reply("r1")
        .reply("r2")
        .reply("r3")
        .reply("r4")
        .reply("r5")
        .build();
    let src = r#"
        (defagent default-bot {:model "m-default"})
        (defagent tuned-bot {:model "m-tuned"
                             :max-tokens 16384
                             :temperature 0.3
                             :reasoning-effort :medium
                             :timeout 45000})
        (define anon-bot (agent {:model "m-anon" :max-tokens 12000}))
        (list
          (agent/max-tokens default-bot)
          (agent/max-tokens tuned-bot)
          (agent/max-tokens anon-bot)
          (agent/run default-bot "p1")
          (agent/run tuned-bot "p2")
          (:response (agent/run tuned-bot "p3"
            {:model "m-override"
             :max-tokens 32768
             :temperature 0.1
             :reasoning-effort :high
             :timeout 90000}))
          (:response (agent/run tuned-bot "p4" {:max-tokens nil}))
          (agent/run anon-bot "p5"))
    "#;
    let (result, recorder) = eval_with_fake(src, fake);
    let list = result.expect("agent/run overrides succeed");
    let items = list.as_seq().expect("list");
    assert!(items[0].is_nil());
    assert_eq!(items[1].as_int(), Some(16384));
    assert_eq!(items[2].as_int(), Some(12000));

    let reqs = recorder.requests();
    assert_eq!(reqs.len(), 5);

    // 1: default-bot sends max_tokens: None
    assert_eq!(reqs[0].model, "m-default");
    assert_eq!(reqs[0].max_tokens, None);
    assert_eq!(reqs[0].temperature, None);
    assert_eq!(reqs[0].reasoning_effort, None);
    assert_eq!(reqs[0].timeout_ms, None);

    // 2: tuned-bot inherits its defagent settings
    assert_eq!(reqs[1].model, "m-tuned");
    assert_eq!(reqs[1].max_tokens, Some(16384));
    assert_eq!(reqs[1].temperature, Some(0.3));
    assert_eq!(reqs[1].reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(reqs[1].timeout_ms, Some(45000));

    // 3: agent/run opts override defagent settings
    assert_eq!(reqs[2].model, "m-override");
    assert_eq!(reqs[2].max_tokens, Some(32768));
    assert_eq!(reqs[2].temperature, Some(0.1));
    assert_eq!(reqs[2].reasoning_effort.as_deref(), Some("high"));
    assert_eq!(reqs[2].timeout_ms, Some(90000));

    // 4: explicit {:max-tokens nil} clears the agent cap back to None
    assert_eq!(reqs[3].max_tokens, None);

    // 5: anonymous (agent {...}) honors :max-tokens
    assert_eq!(reqs[4].model, "m-anon");
    assert_eq!(reqs[4].max_tokens, Some(12000));
}

#[test]
fn agent_rejects_invalid_max_tokens_and_on_max_tokens() {
    for src in [
        r#"(defagent b {:max-tokens 0})"#,
        r#"(defagent b {:max-tokens -10})"#,
        r#"(defagent b {:on-max-tokens :invalid})"#,
        r#"(agent {:max-tokens 0})"#,
        r#"(defagent b {}) (agent/run b "hi" {:max-tokens 0})"#,
        r#"(defagent b {}) (agent/run b "hi" {:on-max-tokens :bogus})"#,
    ] {
        let fake = FakeProvider::builder("fake").reply("unused").build();
        let (result, _) = eval_with_fake(src, fake);
        assert!(result.is_err(), "expected error for: {src}");
    }
}

#[test]
fn agent_run_reports_stop_reason_for_end_turn_max_tokens_and_max_turns() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .reply("complete")
        .reply_with_stop_reason("cut off", "max_tokens")
        .tool_call("c1", "ping", serde_json::json!({}))
        .build();
    let src = r#"
        (deftool ping "Ping" {} (lambda () "pong"))
        (defagent bot {:model "fake-model" :tools [ping] :max-turns 1})
        (list
          (:stop-reason (agent/run bot "normal" {}))
          (let ((r (agent/run bot "truncated" {})))
            (list (:response r) (:stop-reason r)))
          (:stop-reason (agent/run bot "loop" {})))
    "#;
    let (result, _) = eval_with_fake(src, fake);
    let items = result.expect("runs succeed");
    let seq = items.as_seq().expect("list");
    assert_eq!(seq[0].as_keyword().as_deref(), Some("end-turn"));
    let trunc = seq[1].as_seq().expect("pair");
    assert_eq!(trunc[0].as_str(), Some("cut off"));
    assert_eq!(trunc[1].as_keyword().as_deref(), Some("max-tokens"));
    assert_eq!(seq[2].as_keyword().as_deref(), Some("max-turns"));
}

#[test]
fn agent_run_on_max_tokens_error_and_continue_cooperative_and_blocking() {
    // 1. :on-max-tokens :error raises an LLM error (cooperative)
    let fake_err = FakeProvider::builder("fake")
        .reply_with_stop_reason("half", "max_tokens")
        .build();
    let err_src = r#"
        (defagent bot {:model "fake-model" :on-max-tokens :error})
        (agent/run bot "go" {})
    "#;
    let (res, _) = eval_with_fake(err_src, fake_err);
    let err_msg = res.expect_err("expected truncation error").to_string();
    assert!(
        err_msg.contains("truncated"),
        "expected truncation error message, got: {err_msg}"
    );

    // 2. :on-max-tokens :continue stitches partial chunks until end_turn (cooperative)
    let fake_cont = FakeProvider::builder("fake")
        .reply_with_stop_reason("Hello, ", "max_tokens")
        .reply_with_stop_reason("world!", "end_turn")
        .build();
    let cont_src = r#"
        (defagent bot {:model "fake-model" :max-turns 1})
        (let ((r (agent/run bot "write" {:on-max-tokens :continue})))
          (list (:response r) (:stop-reason r)))
    "#;
    let (res, rec) = eval_with_fake(cont_src, fake_cont);
    let pair = res.expect("continuation succeeds");
    let items = pair.as_seq().expect("pair");
    assert_eq!(items[0].as_str(), Some("Hello, world!"));
    assert_eq!(items[1].as_keyword().as_deref(), Some("end-turn"));
    assert_eq!(rec.call_count(), 2);

    // 3. :on-max-tokens :continue caps at 3 continuations (4 total calls) and keeps :max-tokens
    let fake_cap = FakeProvider::builder("fake")
        .reply_with_stop_reason("A", "max_tokens")
        .reply_with_stop_reason("B", "max_tokens")
        .reply_with_stop_reason("C", "max_tokens")
        .reply_with_stop_reason("D", "max_tokens")
        .build();
    let (res, rec) = eval_with_fake(cont_src, fake_cap);
    let pair = res.expect("capped continuation returns partial");
    let items = pair.as_seq().expect("pair");
    assert_eq!(items[0].as_str(), Some("ABCD"));
    assert_eq!(items[1].as_keyword().as_deref(), Some("max-tokens"));
    assert_eq!(rec.call_count(), 4);

    // 4. Blocking host path matches cooperative path for :continue and :error
    let interp = Interpreter::new();
    reset_runtime_state();
    let fake_host = FakeProvider::builder("fake")
        .reply_with_stop_reason("Host ", "length")
        .reply_with_stop_reason("done", "stop")
        .build();
    register_test_provider(Box::new(fake_host));
    let thunk = interp
        .eval_str_compiled(&format!("(fn () {cont_src})"))
        .expect("compile host thunk");
    let host_res = sema_core::call_callback(&interp.ctx, &thunk, &[]).expect("host continue");
    let host_items = host_res.as_seq().expect("host pair");
    assert_eq!(host_items[0].as_str(), Some("Host done"));
    assert_eq!(host_items[1].as_keyword().as_deref(), Some("end-turn"));
}

#[test]
fn agent_run_truncated_tool_call_recovers_without_running_handler() {
    let run_case = |cooperative: bool, stop_reason: &str, args_truncated: bool| {
        let fake = FakeProvider::builder("fake")
            .model("fake-model")
            .tool_call_with_stop_reason(
                "call_trunc",
                "write-doc",
                serde_json::json!({"path": "report.py"}),
                stop_reason,
                args_truncated,
            )
            .tool_call(
                "call_ok",
                "write-doc",
                serde_json::json!({"path": "report.py", "content": "print(1)"}),
            )
            .reply("wrote report.py")
            .build();
        let src = r#"
            (define calls 0)
            (define auth-calls 0)
            (deftool write-doc "Write file"
              {:path {:type :string} :content {:type :string}}
              (lambda (path content)
                (set! calls (+ calls 1))
                (str path ":" (string-length content))))
            (defagent coder {:model "fake-model" :tools [write-doc] :max-tokens 4096 :max-turns 5})
            (let ((r (agent/run coder "write report"
                       {:authorize-tool-call (lambda (_c) (set! auth-calls (+ auth-calls 1)) :allow)})))
              (list (:response r) (:stop-reason r) calls auth-calls))
        "#;
        let (res, rec) = if cooperative {
            eval_with_fake(src, fake)
        } else {
            let interp = Interpreter::new();
            reset_runtime_state();
            let rec = fake.recorder();
            register_test_provider(Box::new(fake));
            let thunk = interp
                .eval_str_compiled(&format!("(fn () {src})"))
                .expect("compile host thunk");
            let res = sema_core::call_callback(&interp.ctx, &thunk, &[]);
            (res, rec)
        };
        let val = res.expect("agent recovers from truncated tool call");
        let items = val.as_seq().expect("list");
        assert_eq!(items[0].as_str(), Some("wrote report.py"));
        assert_eq!(items[1].as_keyword().as_deref(), Some("end-turn"));
        assert_eq!(
            items[2].as_int(),
            Some(1),
            "handler runs only for complete call"
        );
        assert_eq!(
            items[3].as_int(),
            Some(1),
            "authorizer is not invoked for truncated call"
        );
        let reqs = rec.requests();
        assert_eq!(reqs.len(), 3);
        let round2_tool_msg = reqs[1]
            .messages
            .iter()
            .find(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some("call_trunc"))
            .expect("correlated truncation error tool result on round 2");
        let err_text = round2_tool_msg.content.to_text();
        assert!(
            err_text.contains("truncated") && err_text.contains("4096"),
            "expected clear truncation recovery message, got: {err_text}"
        );
    };

    // Anthropic-style partial valid JSON with stop_reason="max_tokens" (cooperative + blocking)
    run_case(true, "max_tokens", false);
    run_case(false, "max_tokens", false);
    // OpenAI-style malformed JSON args flagged by arguments_truncated=true
    run_case(true, "tool_calls", true);
    run_case(false, "tool_calls", true);
}

#[test]
fn llm_model_info_returns_pricing_and_limits() {
    let fake = FakeProvider::builder("fake").build();
    let src = r#"
        (let ((sonnet (llm/model-info "claude-sonnet-4-6"))
              (gpt55 (llm/model-info :openai "gpt-5.5"))
              (missing (llm/model-info "nonexistent-model-xyz")))
          (list (:context-window sonnet)
                (:output-limit sonnet)
                (:cache-write-cost sonnet)
                (:input-limit gpt55)
                missing))
    "#;
    let (res, _) = eval_with_fake(src, fake);
    let items = res.expect("llm/model-info succeeds");
    let seq = items.as_seq().expect("list");
    assert!(seq[0].as_int().unwrap_or(0) >= 200_000);
    assert!(seq[1].as_int().unwrap_or(0) >= 64_000);
    assert_eq!(seq[2].as_float(), Some(3.75));
    assert_eq!(seq[3].as_int(), Some(922_000));
    assert!(seq[4].is_nil());
}

#[test]
fn cassette_replays_legacy_4096_entries_when_max_tokens_is_omitted() {
    let dir = std::env::temp_dir().join(format!("sema-legacy-cassette-{}", std::process::id()));
    let tape_path = dir.join("legacy.jsonl");
    let _ = std::fs::remove_dir_all(&dir);

    // Build a tape entry using the legacy key (explicit :max-tokens 4096).
    let fake_record = FakeProvider::builder("fake")
        .model("fake-model")
        .reply("recorded-legacy")
        .build();
    let record_src = format!(
        r#"(llm/with-cassette "{}" {{:mode :record}}
             (fn () (llm/complete "hello legacy" {{:max-tokens 4096}})))"#,
        tape_path.display()
    );
    let (rec_res, _) = eval_with_fake(&record_src, fake_record);
    assert_eq!(
        rec_res.expect("record succeeds").as_str(),
        Some("recorded-legacy")
    );

    // Replay with max-tokens omitted (now None) in strict :replay mode — must hit legacy entry.
    let fake_unused = FakeProvider::builder("fake").model("fake-model").build();
    let replay_src = format!(
        r#"(llm/with-cassette "{}" {{:mode :replay}}
             (fn () (llm/complete "hello legacy")))"#,
        tape_path.display()
    );
    let (rep_res, rep_rec) = eval_with_fake(&replay_src, fake_unused);
    assert_eq!(
        rep_res.expect("legacy replay succeeds").as_str(),
        Some("recorded-legacy")
    );
    assert_eq!(rep_rec.call_count(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

// ── PR 2: Long-context tool-result bounding, hybrid tracking, compaction ─────

#[test]
fn agent_run_bounds_large_tool_result_inline_and_honors_nil_unlimited() {
    // 1. Default bounds truncate a 3,000-line / ~80 KiB tool result keeping head+tail.
    let fake_default = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("c1", "big-output", serde_json::json!({}))
        .reply("saw bounded output")
        .build();
    let src_default = r#"
        (deftool big-output "Emit big log" {}
          (lambda ()
            (let ((mid (string/repeat "0123456789abcdef0123456789abcdef\n" 2500)))
              (str "HEADER_START\n" mid "FOOTER_END"))))
        (defagent bot {:model "fake-model" :tools [big-output] :max-turns 3})
        (agent/run bot "inspect" {:compaction #f})
    "#;
    let (res, rec) = eval_with_fake(src_default, fake_default);
    assert_eq!(
        res.expect("default bounded run succeeds")
            .as_map_rc()
            .unwrap()
            .get(&sema_core::Value::keyword("response"))
            .and_then(|v| v.as_str()),
        Some("saw bounded output")
    );
    let reqs = rec.requests();
    assert_eq!(reqs.len(), 2);
    let tool_msg = reqs[1]
        .messages
        .iter()
        .find(|m| m.role == "tool")
        .expect("tool result in round 2");
    let tool_text = tool_msg.content.to_text();
    assert!(tool_text.starts_with("HEADER_START\n"));
    assert!(tool_text.ends_with("FOOTER_END"));
    assert!(tool_text.contains("[... truncated "));
    assert!(
        tool_text.len() < 55_000,
        "expected inline bounding under ~50 KiB, got {} bytes",
        tool_text.len()
    );

    // 2. Explicit nil bounds disable truncation completely.
    let fake_unbounded = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("c1", "big-output", serde_json::json!({}))
        .reply("saw full output")
        .build();
    let src_unbounded = r#"
        (deftool big-output "Emit big log" {}
          (lambda ()
            (let ((mid (string/repeat "0123456789abcdef0123456789abcdef\n" 2500)))
              (str "HEADER_START\n" mid "FOOTER_END"))))
        (defagent bot {:model "fake-model"
                       :tools [big-output]
                       :max-tool-result-bytes nil
                       :max-tool-result-lines nil})
        (agent/run bot "inspect" {:compaction #f})
    "#;
    let (res2, rec2) = eval_with_fake(src_unbounded, fake_unbounded);
    res2.expect("unbounded run succeeds");
    let tool_text2 = rec2.requests()[1]
        .messages
        .iter()
        .find(|m| m.role == "tool")
        .unwrap()
        .content
        .to_text();
    assert!(!tool_text2.contains("[... truncated "));
    assert!(tool_text2.len() > 80_000);
}

#[test]
fn agent_run_proactive_compaction_reuses_live_prefix_and_preserves_correlation() {
    let run_case = |cooperative: bool| {
        let fake = FakeProvider::builder("fake")
            .model("fake-model")
            // Round 1: tool call 1 (usage reports 150 input tokens)
            .tool_call("c1", "step-tool", serde_json::json!({"n": 1}))
            // Round 2: tool call 2 (usage reports 900 input tokens -> exceeds compact-at 600!)
            .tool_call("c2", "step-tool", serde_json::json!({"n": 2}))
            // Compaction call (live-prefix): returns structured checkpoint
            .reply("## Objective\nFinish steps\n## Work State\n- Completed: step 1")
            // Round 3 (after compaction): final reply
            .reply("All done after compaction")
            .build();
        // Seed usage high enough via long tool results so hybrid tracker crosses compact-at 600.
        let src = r#"
            (define compact-events '())
            (deftool step-tool "Run step" {:n {:type :number}}
              (lambda (n)
                (str "step-" n "-" (string/repeat "abcdefghij" (if (= n 1) 80 220)))))
            (defagent worker {:system "Be thorough."
                              :model "fake-model"
                              :tools [step-tool]
                              :context-window 2000
                              :compact-at 500
                              :keep-recent-tokens 200
                              :max-turns 5})
            (let ((r (agent/run worker "Do two steps"
                       {:on-compact (lambda (ev)
                                      (set! compact-events (append compact-events (list ev))))})))
              (list (:response r)
                    (:compactions r)
                    (:stop-reason r)
                    (length compact-events)
                    (:reason (car compact-events))
                    (:strategy (car compact-events))))
        "#;
        let (res, rec) = if cooperative {
            eval_with_fake(src, fake)
        } else {
            let interp = Interpreter::new();
            reset_runtime_state();
            let rec = fake.recorder();
            register_test_provider(Box::new(fake));
            let thunk = interp
                .eval_str_compiled(&format!("(fn () {src})"))
                .expect("compile host thunk");
            let res = sema_core::call_callback(&interp.ctx, &thunk, &[]);
            (res, rec)
        };
        let val = res.expect("proactive compaction run succeeds");
        let items = val.as_seq().expect("list");
        assert_eq!(items[0].as_str(), Some("All done after compaction"));
        assert_eq!(items[1].as_int(), Some(1));
        assert_eq!(items[2].as_keyword().as_deref(), Some("end-turn"));
        assert_eq!(items[3].as_int(), Some(1));
        assert_eq!(items[4].as_keyword().as_deref(), Some("proactive"));
        assert_eq!(items[5].as_keyword().as_deref(), Some("live-prefix"));

        let reqs = rec.requests();
        assert_eq!(
            reqs.len(),
            4,
            "2 tool rounds + 1 compaction + 1 final round"
        );

        // Request 3 (index 2) is the live-prefix compaction call: preserves system + tools.
        assert_eq!(reqs[2].system.as_deref(), Some("Be thorough."));
        assert!(
            !reqs[2].tools.is_empty(),
            "live-prefix compaction keeps tools intact for prompt-cache reuse"
        );
        assert!(reqs[2]
            .messages
            .last()
            .unwrap()
            .content
            .to_text()
            .contains("## Objective"));

        // Request 4 (index 3) is the post-compaction round: starts with checkpoint
        // and has zero orphaned tool results.
        let post_msgs = &reqs[3].messages;
        assert!(post_msgs[0]
            .content
            .to_text()
            .starts_with(sema_llm::context::COMPACTION_MARKER_PREFIX));
        for m in post_msgs {
            if m.role == "tool" {
                let id = m.tool_call_id.as_deref().unwrap();
                assert!(
                    post_msgs
                        .iter()
                        .any(|a| a.tool_calls.iter().any(|tc| tc.id == id)),
                    "orphaned tool result {id} after compaction"
                );
            }
        }
    };

    run_case(true);
    run_case(false);
}

#[test]
fn agent_run_proactive_compaction_falls_back_to_flat_shrink_on_overflow() {
    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        // Round 1: tool call producing bulky output
        .tool_call("c1", "bulk", serde_json::json!({}))
        // Round 2: triggers proactive compaction -> live-prefix call overflows!
        .error(LlmError::Api {
            status: 400,
            message: "prompt is too long: 210000 tokens > 200000 maximum".into(),
        })
        // Flat shrink attempt 0 (0.85) also overflows with 413!
        .error(LlmError::Api {
            status: 413,
            message: "Request too large for model".into(),
        })
        // Flat shrink attempt 1 (0.70, ClipTools) succeeds!
        .reply("## Objective\nRecovered via flat shrink")
        // Final agent turn succeeds!
        .reply("Recovered cleanly")
        .build();
    let src = r#"
        (define strat nil)
        (deftool bulk "Emit text" {}
          (lambda () (string/repeat "0123456789" 300)))
        (defagent bot {:model "fake-model"
                       :tools [bulk]
                       :context-window 2000
                       :compact-at 400
                       :keep-recent-tokens 100
                       :max-turns 5})
        (let ((r (agent/run bot "start"
                   {:on-compact (lambda (ev) (set! strat (:strategy ev)))})))
          (list (:response r) (:compactions r) strat))
    "#;
    let (res, rec) = eval_with_fake(src, fake);
    let val = res.expect("flat shrink fallback succeeds");
    let items = val.as_seq().expect("list");
    assert_eq!(items[0].as_str(), Some("Recovered cleanly"));
    assert_eq!(items[1].as_int(), Some(1));
    assert_eq!(items[2].as_keyword().as_deref(), Some("flat-text"));

    let reqs = rec.requests();
    assert_eq!(reqs.len(), 5);
    // Requests 2 and 3 (indices 2, 3) are flat shrink attempts: no tools attached.
    assert!(reqs[2].tools.is_empty());
    assert!(reqs[3].tools.is_empty());
}

#[test]
fn agent_run_reactive_overflow_compacts_and_retries_and_respects_disable() {
    let run_reactive = |cooperative: bool| {
        let fake = FakeProvider::builder("fake")
            .model("fake-model")
            // Round 1: normal tool call
            .tool_call("c1", "fetch", serde_json::json!({}))
            // Round 2: provider rejects with context_length_exceeded
            .error(LlmError::Api {
                status: 400,
                message: "This model's maximum context length is 128000 tokens.".into(),
            })
            // Reactive compaction (flat-text) succeeds
            .reply("## Objective\nCompacted after overflow")
            // Round 2 retry succeeds!
            .reply("Recovered after overflow")
            .build();
        let src = r#"
            (define reason nil)
            (deftool fetch "Fetch data" {} (lambda () "fetched payload"))
            (defagent bot {:model "fake-model" :tools [fetch] :max-turns 5})
            (let ((r (agent/run bot "do work"
                       {:on-compact (lambda (ev) (set! reason (:reason ev)))})))
              (list (:response r) (:compactions r) (:stop-reason r) reason))
        "#;
        let (res, rec) = if cooperative {
            eval_with_fake(src, fake)
        } else {
            let interp = Interpreter::new();
            reset_runtime_state();
            let rec = fake.recorder();
            register_test_provider(Box::new(fake));
            let thunk = interp
                .eval_str_compiled(&format!("(fn () {src})"))
                .expect("compile host thunk");
            let res = sema_core::call_callback(&interp.ctx, &thunk, &[]);
            (res, rec)
        };
        let val = res.expect("reactive overflow recovery succeeds");
        let items = val.as_seq().expect("list");
        assert_eq!(items[0].as_str(), Some("Recovered after overflow"));
        assert_eq!(items[1].as_int(), Some(1));
        assert_eq!(items[2].as_keyword().as_deref(), Some("end-turn"));
        assert_eq!(items[3].as_keyword().as_deref(), Some("overflow"));
        assert_eq!(rec.call_count(), 4);
    };

    run_reactive(true);
    run_reactive(false);

    // When :compaction #f is set, overflow error surfaces immediately without compacting.
    let fake_disabled = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("c1", "fetch", serde_json::json!({}))
        .error(LlmError::Api {
            status: 400,
            message: "This model's maximum context length is 128000 tokens.".into(),
        })
        .build();
    let disabled_src = r#"
        (deftool fetch "Fetch data" {} (lambda () "fetched payload"))
        (defagent bot {:model "fake-model" :tools [fetch] :compaction #f})
        (agent/run bot "do work" {})
    "#;
    let (res_dis, rec_dis) = eval_with_fake(disabled_src, fake_disabled);
    assert!(res_dis
        .expect_err("disabled compaction must surface overflow")
        .to_string()
        .contains("maximum context length"));
    assert_eq!(rec_dis.call_count(), 2);
}

#[test]
fn agent_run_forwards_num_ctx_to_provider_request() {
    let fake = FakeProvider::builder("fake")
        .model("gemma4")
        .reply("ok1")
        .reply("ok2")
        .build();
    let src = r#"
        (defagent local-bot {:model "gemma4" :num-ctx 32768})
        (list
          (agent/run local-bot "hi")
          (:response (agent/run local-bot "hi2" {:num-ctx 65536})))
    "#;
    let (res, rec) = eval_with_fake(src, fake);
    res.expect("num-ctx runs succeed");
    let reqs = rec.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].num_ctx, Some(32_768));
    assert_eq!(reqs[1].num_ctx, Some(65_536));
}

#[test]
fn agent_run_reactive_overflow_compacts_single_oversized_tool_turn() {
    let fake = FakeProvider::builder("openai")
        .model("gpt-4o-mini")
        // Round 1: tool call returning one huge unbounded payload
        .tool_call("c1", "huge-corpus", serde_json::json!({}))
        // Round 2: overflows because the single tool turn itself exceeds 128K
        .error(LlmError::Api {
            status: 400,
            message: "This model's maximum context length is 128000 tokens. However, your messages resulted in 143171 tokens.".into(),
        })
        // Reactive flat-text compaction summarizes the ENTIRE 3-message history (including the huge tool result)
        .reply("## Objective\nSummarize corpus\n## Important Context\nMarker: OK_9942")
        // Round 2 retry now sends a compact 1-message checkpoint and succeeds
        .reply("Found OK_9942")
        .build();
    let src = r#"
        (deftool huge-corpus "Return huge payload" {}
          (lambda () (str (string/repeat "0123456789" 2500) " MARKER_OK_9942")))
        (defagent bot {:model "gpt-4o-mini"
                       :tools [huge-corpus]
                       :max-tool-result-bytes nil
                       :max-tool-result-lines nil
                       :compact-at 300000
                       :max-turns 4})
        (let ((r (agent/run bot "inspect" {})))
          (list (:response r) (:compactions r) (:stop-reason r)))
    "#;
    let (res, rec) = eval_with_fake(src, fake);
    let val = res.expect("single oversized turn recovers on overflow");
    let items = val.as_seq().unwrap();
    assert_eq!(items[0].as_str(), Some("Found OK_9942"));
    assert_eq!(items[1].as_int(), Some(1));
    assert_eq!(items[2].as_keyword().as_deref(), Some("end-turn"));

    let reqs = rec.requests();
    assert_eq!(reqs.len(), 4);
    // Request 2 (compaction) must have received the huge tool payload (not just the tiny user msg).
    let compact_text = reqs[2].messages[0].content.to_text();
    assert!(
        compact_text.contains("MARKER_OK_9942"),
        "full-history compaction must include the oversized tool result"
    );
    // Request 3 (retry) must be a compact 1-message checkpoint, NOT the 25 KB tool output.
    assert_eq!(reqs[3].messages.len(), 1);
    let retry_text = reqs[3].messages[0].content.to_text();
    assert!(retry_text.starts_with(sema_llm::context::COMPACTION_MARKER_PREFIX));
    assert!(
        retry_text.len() < 1_000,
        "retry must actually be smaller, got {}",
        retry_text.len()
    );
}

// ── PR 3: Prompt caching policy, cache-aware cost accounting, keep-alive ─────

#[test]
fn prompt_cache_default_scope_and_overrides() {
    use sema_llm::types::PromptCacheMode;

    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .reply("a1") // agent default ON
        .reply("a2") // agent with :prompt-cache {:ttl "1h"}
        .reply("a3") // per-run override :prompt-cache #f
        .reply("c1") // single-shot llm/complete default OFF
        .reply("c2") // single-shot llm/complete opt-in {:ttl "1h"}
        .reply("s1") // conversation/say default ON
        .reply("b1") // llm/batch with :system -> ON (item 1)
        .reply("b2") // llm/batch with :system -> ON (item 2)
        .reply("b3") // llm/batch without :system -> OFF
        .build();
    let src = r#"
        (defagent default-bot {:model "fake-model" :system "sys"})
        (defagent ttl-bot {:model "fake-model" :system "sys" :prompt-cache {:ttl "1h"}})
        (agent/run default-bot "hi" {:conversation-id "conv-agent-1"})
        (agent/run ttl-bot "hi2" {:conversation-id "conv-agent-2"})
        (agent/run ttl-bot "hi3" {:prompt-cache #f :conversation-id "conv-agent-3"})
        (llm/complete "one-shot")
        (llm/complete "one-shot-cached" {:system "big doc" :prompt-cache {:ttl "1h"} :conversation-id "conv-c2"})
        (let ((conv (conversation/new {:model "fake-model" :conversation-id "conv-s1"})))
          (conversation/say conv "hello"))
        (llm/batch ["p1" "p2"] {:system "shared system"})
        (llm/batch ["p3"])
        "done"
    "#;
    let (res, rec) = eval_with_fake(src, fake);
    assert_eq!(
        res.expect("prompt-cache run succeeds").as_str(),
        Some("done")
    );
    let reqs = rec.requests();
    assert_eq!(reqs.len(), 9);

    // 0: agent default -> On { ttl: None }, key = conv-agent-1
    assert_eq!(reqs[0].prompt_cache, PromptCacheMode::On { ttl: None });
    assert_eq!(reqs[0].prompt_cache_key.as_deref(), Some("conv-agent-1"));

    // 1: agent {:ttl "1h"} -> On { ttl: Some("1h") }, key = conv-agent-2
    assert_eq!(
        reqs[1].prompt_cache,
        PromptCacheMode::On {
            ttl: Some("1h".into())
        }
    );
    assert_eq!(reqs[1].prompt_cache_key.as_deref(), Some("conv-agent-2"));

    // 2: per-run :prompt-cache #f overrides agent -> Off, no key
    assert_eq!(reqs[2].prompt_cache, PromptCacheMode::Off);
    assert_eq!(reqs[2].prompt_cache_key, None);

    // 3: single-shot llm/complete -> Off
    assert_eq!(reqs[3].prompt_cache, PromptCacheMode::Off);
    assert_eq!(reqs[3].prompt_cache_key, None);

    // 4: single-shot llm/complete explicit opt-in -> On { ttl: Some("1h") }
    assert_eq!(
        reqs[4].prompt_cache,
        PromptCacheMode::On {
            ttl: Some("1h".into())
        }
    );
    assert_eq!(reqs[4].prompt_cache_key.as_deref(), Some("conv-c2"));

    // 5: conversation/say -> On { ttl: None }, inherits conversation-id
    assert_eq!(reqs[5].prompt_cache, PromptCacheMode::On { ttl: None });
    assert_eq!(reqs[5].prompt_cache_key.as_deref(), Some("conv-s1"));

    // 6 & 7: llm/batch with :system -> On { ttl: None } with ONE shared batch key
    assert_eq!(reqs[6].prompt_cache, PromptCacheMode::On { ttl: None });
    assert_eq!(reqs[7].prompt_cache, PromptCacheMode::On { ttl: None });
    assert!(reqs[6].prompt_cache_key.is_some());
    assert_eq!(reqs[6].prompt_cache_key, reqs[7].prompt_cache_key);

    // 8: llm/batch without :system -> Off
    assert_eq!(reqs[8].prompt_cache, PromptCacheMode::Off);
    assert_eq!(reqs[8].prompt_cache_key, None);
}

#[test]
fn cache_aware_cost_accounting_for_anthropic_and_openai() {
    // 1. Anthropic additive semantics (claude-sonnet-4-6: input=$3, output=$15, read=$0.3, write=$3.75)
    let fake_anth = FakeProvider::builder("anthropic")
        .model("claude-sonnet-4-6")
        .reply_with_cache_usage("cached reply", 1_000, 500, 100_000, 20_000)
        .build();
    let src_anth = r#"
        (defagent bot {:model "claude-sonnet-4-6"})
        (let ((r (agent/run bot "hi" {})))
          (list (:cost-usd (:usage r))
                (:cache-read-tokens (:usage r))
                (:cache-creation-tokens (:usage r))
                (:cost-usd (llm/session-usage))))
    "#;
    let (res_a, _) = eval_with_fake(src_anth, fake_anth);
    let items_a = res_a.expect("anthropic cache cost run");
    let seq_a = items_a.as_seq().unwrap();
    // (1_000*3 + 100_000*0.3 + 20_000*3.75 + 500*15) / 1e6 = 0.1155
    let expected_anth = 0.1155;
    let run_cost = seq_a[0].as_float().expect("run cost float");
    assert!(
        (run_cost - expected_anth).abs() < 1e-9,
        "anthropic run cost={run_cost}, expected={expected_anth}"
    );
    assert_eq!(seq_a[1].as_int(), Some(100_000));
    assert_eq!(seq_a[2].as_int(), Some(20_000));
    let session_cost = seq_a[3].as_float().expect("session cost float");
    assert!((session_cost - expected_anth).abs() < 1e-9);

    // 2. OpenAI inclusive semantics (gpt-5.5: cached_tokens is a subset of prompt_tokens)
    let info = sema_llm::pricing::model_info_for("openai", "gpt-5.5").expect("gpt-5.5 info");
    let read_rate = info.cache_read_cost.unwrap_or(info.input_cost * 0.10);
    let expected_oai =
        (20_000.0 * info.input_cost + 80_000.0 * read_rate + 1_000.0 * info.output_cost) / 1e6;

    let fake_oai = FakeProvider::builder("openai")
        .model("gpt-5.5")
        .reply_with_cache_usage("cached openai", 100_000, 1_000, 80_000, 0)
        .build();
    let src_oai = r#"
        (defagent bot {:model "gpt-5.5"})
        (:cost-usd (:usage (agent/run bot "hi" {})))
    "#;
    let (res_o, _) = eval_with_fake(src_oai, fake_oai);
    let oai_cost = res_o
        .expect("openai cache cost run")
        .as_float()
        .expect("openai cost float");
    assert!(
        (oai_cost - expected_oai).abs() < 1e-9,
        "openai cost={oai_cost}, expected={expected_oai}"
    );
}

#[test]
fn keep_alive_forwards_to_provider_requests() {
    let fake = FakeProvider::builder("ollama")
        .model("gemma4")
        .reply("ok1")
        .reply("ok2")
        .reply("ok3")
        .build();
    let src = r#"
        (defagent local-bot {:model "gemma4" :keep-alive "30m"})
        (agent/run local-bot "hi")
        (agent/run local-bot "hi2" {:keep-alive 0})
        (llm/complete "one-shot" {:keep-alive "15m"})
    "#;
    let (res, rec) = eval_with_fake(src, fake);
    res.expect("keep-alive runs succeed");
    let reqs = rec.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].keep_alive, Some(serde_json::json!("30m")));
    assert_eq!(reqs[1].keep_alive, Some(serde_json::json!(0)));
    assert_eq!(reqs[2].keep_alive, Some(serde_json::json!("15m")));
}

#[test]
fn compaction_live_prefix_reuses_prompt_cache_and_flat_fallback_disables_it() {
    use sema_llm::types::PromptCacheMode;

    let fake = FakeProvider::builder("fake")
        .model("fake-model")
        .tool_call("c1", "bulk", serde_json::json!({}))
        // Proactive live-prefix compaction request overflows -> triggers flat fallback
        .error(LlmError::Api {
            status: 400,
            message: "prompt is too long: 210000 tokens > 200000 maximum".into(),
        })
        // Flat fallback succeeds
        .reply("## Objective\nFlat summary")
        // Final turn succeeds
        .reply("Done")
        .build();
    let src = r#"
        (deftool bulk "Emit text" {} (lambda () (string/repeat "0123456789" 300)))
        (defagent bot {:model "fake-model"
                       :tools [bulk]
                       :context-window 2000
                       :compact-at 400
                       :keep-recent-tokens 100
                       :keep-alive "30m"
                       :max-turns 5})
        (:response (agent/run bot "start" {:conversation-id "conv-compact-cache"}))
    "#;
    let (res, rec) = eval_with_fake(src, fake);
    assert_eq!(res.expect("run succeeds").as_str(), Some("Done"));
    let reqs = rec.requests();
    assert_eq!(reqs.len(), 4);
    // Request 1 (index 1) = live-prefix compaction: keeps prompt_cache ON, conv key, keep_alive.
    assert_eq!(reqs[1].prompt_cache, PromptCacheMode::On { ttl: None });
    assert_eq!(
        reqs[1].prompt_cache_key.as_deref(),
        Some("conv-compact-cache")
    );
    assert_eq!(reqs[1].keep_alive, Some(serde_json::json!("30m")));
    // Request 2 (index 2) = flat-text fallback: disables prompt_cache, keeps keep_alive.
    assert_eq!(reqs[2].prompt_cache, PromptCacheMode::Off);
    assert_eq!(reqs[2].prompt_cache_key, None);
    assert_eq!(reqs[2].keep_alive, Some(serde_json::json!("30m")));
}
