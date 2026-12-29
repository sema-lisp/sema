//! LLM cassette (record/replay) tests — keyless, deterministic, offline.
//!
//! These prove the cassette folds correctly into the features it sits beside:
//! - replay returns the recorded content (no provider call),
//! - replay reports the *recorded* usage (cost/budget accounting stays exercised),
//! - replay still emits the OpenTelemetry `chat` span with the recorded tokens,
//! - a `:replay` miss is a hard error,
//! - the tape never stores the prompt text (redaction by construction).

use sema_eval::Interpreter;
use sema_llm::builtins::{register_test_provider, reset_runtime_state};
use sema_llm::fake::FakeProvider;

/// Unique tape path per test so parallel tests don't collide.
fn tape_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "sema-cassette-{}-{}.jsonl",
        std::process::id(),
        name
    ))
}

use crate::common::sema_path;

/// Run `src` against a fresh interpreter with `fake` installed as the default provider.
fn run(src: &str, fake: FakeProvider) -> Result<sema_core::Value, sema_core::SemaError> {
    let interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(fake));
    interp.eval_str_compiled(src)
}

#[test]
fn records_then_replays_without_calling_provider() {
    let path = tape_path("roundtrip");
    let _ = std::fs::remove_file(&path);

    // Record: a fake that replies "first answer" once.
    let rec = FakeProvider::builder("fake")
        .model("m")
        .reply("first answer")
        .build();
    let recorded = run(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :record}}
                 (fn () (llm/complete "the prompt" {{:model "m"}})))"#,
            sema_path(&path)
        ),
        rec,
    )
    .expect("record run should succeed");
    assert_eq!(recorded.as_str(), Some("first answer"));

    // Replay: a fake that would ERROR if the provider were actually called. Getting
    // the recorded answer back proves the tape served it, not the provider.
    let replay_fake = FakeProvider::builder("fake")
        .model("m")
        .error(sema_llm::types::LlmError::Api {
            status: 500,
            message: "provider must not be called on replay".into(),
        })
        .build();
    let replayed = run(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :replay}}
                 (fn () (llm/complete "the prompt" {{:model "m"}})))"#,
            sema_path(&path)
        ),
        replay_fake,
    )
    .expect("replay run should succeed without touching the provider");
    assert_eq!(replayed.as_str(), Some("first answer"));

    let _ = std::fs::remove_file(&path);
}

#[test]
fn replay_reports_recorded_usage() {
    let path = tape_path("usage");
    let _ = std::fs::remove_file(&path);

    // Record a reply carrying explicit token usage.
    let rec = FakeProvider::builder("fake")
        .model("m")
        .reply_with_usage("answer", 111, 222)
        .build();
    run(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :record}}
                 (fn () (llm/complete "p" {{:model "m"}})))"#,
            sema_path(&path)
        ),
        rec,
    )
    .expect("record");

    // Replay, then read last-usage — it must reflect the RECORDED tokens (a replay is
    // a stand-in for a real call, unlike a cache hit which reports zero usage).
    let replay_fake = FakeProvider::builder("fake")
        .model("m")
        .reply("ignored")
        .build();
    let usage = run(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :replay}}
                 (fn ()
                   (llm/complete "p" {{:model "m"}})
                   [(:prompt-tokens (llm/last-usage)) (:completion-tokens (llm/last-usage))]))"#,
            sema_path(&path)
        ),
        replay_fake,
    )
    .expect("replay");
    let items = usage.as_seq().expect("vector");
    assert_eq!(
        items[0].as_int(),
        Some(111),
        "replay must report recorded prompt tokens"
    );
    assert_eq!(
        items[1].as_int(),
        Some(222),
        "replay must report recorded completion tokens"
    );

    let _ = std::fs::remove_file(&path);
}

// The "replay still emits an OTel chat span with the recorded tokens" proof lives in
// its own binary (tests/otel_cassette_test.rs) because the OTel testing harness
// installs a *process-global* tracer provider — sibling tests emitting chat spans
// here would pollute the capture.

#[test]
fn replay_miss_is_a_hard_error() {
    let path = tape_path("miss");
    let _ = std::fs::remove_file(&path); // ensure an empty/absent tape

    let fake = FakeProvider::builder("fake")
        .model("m")
        .reply("unused")
        .build();
    let result = run(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :replay}}
                 (fn () (llm/complete "never recorded" {{:model "m"}})))"#,
            sema_path(&path)
        ),
        fake,
    );
    assert!(
        result.is_err(),
        "a replay miss must be a hard error, not a silent provider call"
    );
    let msg = format!("{}", result.unwrap_err());
    assert!(
        msg.contains("cassette miss"),
        "error should name the cassette miss: {msg}"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn records_then_replays_a_streamed_completion() {
    let path = tape_path("stream");
    let _ = std::fs::remove_file(&path);

    // Record a streamed call, accumulating the chunks the callback receives.
    let rec = FakeProvider::builder("fake")
        .model("m")
        .reply("streamed answer")
        .build();
    let recorded = run(
        &format!(
            r#"(define out "")
               (llm/with-cassette "{}" {{:mode :record}}
                 (lambda ()
                   (llm/stream "p" (lambda (c) (set! out (string-append out c))) {{:model "m"}})))
               out"#,
            sema_path(&path)
        ),
        rec,
    )
    .expect("record stream")
    .as_str()
    .map(String::from)
    .expect("string");
    assert_eq!(recorded, "streamed answer");

    // Replay with a fake that errors if called — the recorded chunks must come back.
    let replay_fake = FakeProvider::builder("fake")
        .model("m")
        .error(sema_llm::types::LlmError::Api {
            status: 500,
            message: "must not stream".into(),
        })
        .build();
    let replayed = run(
        &format!(
            r#"(define out "")
               (llm/with-cassette "{}" {{:mode :replay}}
                 (lambda ()
                   (llm/stream "p" (lambda (c) (set! out (string-append out c))) {{:model "m"}})))
               out"#,
            sema_path(&path)
        ),
        replay_fake,
    )
    .expect("replay stream without touching the provider")
    .as_str()
    .map(String::from)
    .expect("string");
    assert_eq!(
        replayed, recorded,
        "replayed chunks must match what was recorded"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn records_then_replays_an_embedding() {
    let path = tape_path("embed");
    let _ = std::fs::remove_file(&path);

    // Record an embedding (FakeProvider scripts the vectors).
    let rec = FakeProvider::builder("fake")
        .model("m")
        .embed(vec![vec![0.1, 0.2, 0.3]])
        .build();
    run(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :record}}
                 (lambda () (llm/embed "some text" {{:model "m"}})))"#,
            sema_path(&path)
        ),
        rec,
    )
    .expect("record embed");

    // Replay with a fake that has no embeddings scripted — it would error if called.
    // Getting a bytevector back proves the tape served it.
    let replay_fake = FakeProvider::builder("fake").model("m").build();
    let replayed = run(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :replay}}
                 (lambda () (llm/embed "some text" {{:model "m"}})))"#,
            sema_path(&path)
        ),
        replay_fake,
    )
    .expect("replay embed without touching the provider");
    assert_eq!(
        replayed.type_name(),
        "bytevector",
        "replay returns the recorded embedding"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn tape_never_stores_the_prompt_text() {
    let path = tape_path("redaction");
    let _ = std::fs::remove_file(&path);

    // A distinctive prompt that must NOT appear on disk (stand-in for any secret a
    // prompt might carry). The tape stores only the response keyed by a hash.
    let secret_prompt = "SUPER-SECRET-PROMPT-marker-9182";
    let rec = FakeProvider::builder("fake").model("m").reply("ok").build();
    run(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :record}}
                 (fn () (llm/complete "{}" {{:model "m"}})))"#,
            sema_path(&path),
            secret_prompt
        ),
        rec,
    )
    .expect("record");

    let on_disk = std::fs::read_to_string(&path).expect("tape file should exist");
    assert!(
        !on_disk.contains(secret_prompt),
        "the prompt text must never be written to the tape (redaction); got:\n{on_disk}"
    );

    let _ = std::fs::remove_file(&path);
}

/// `llm/batch` and `llm/pmap` are not recorded, so strict replay must refuse them
/// before any provider call.
#[test]
fn strict_replay_rejects_batch_and_pmap_without_calling_the_provider() {
    let path = tape_path("batch-reject");
    std::fs::write(&path, "").unwrap();
    for call in [
        r#"(llm/batch (list "a" "b"))"#,
        r#"(llm/pmap (fn (x) x) (list "a" "b"))"#,
    ] {
        let fake = FakeProvider::builder("fake")
            .model("m")
            .reply("live")
            .reply("live")
            .build();
        let recorder = fake.recorder();
        let src = format!(
            r#"(llm/with-cassette "{}" {{:mode :replay}} (fn () {call}))"#,
            sema_path(&path)
        );
        let error = run(&src, fake).expect_err("strict replay must reject the call");
        assert!(
            error.to_string().contains("strict cassette replay"),
            "{call}: {error}"
        );
        assert_eq!(recorder.call_count(), 0, "{call} reached the provider");
    }
    let _ = std::fs::remove_file(&path);
}

/// With the response cache on, a call without `:model` looks up the default
/// provider's model for its cache key. Replay needs no provider, so that lookup
/// must not fail the call.
#[test]
fn replay_with_cache_enabled_needs_no_configured_provider() {
    let path = tape_path("keyless-cache");
    let _ = std::fs::remove_file(&path);
    let fake = FakeProvider::builder("fake")
        .model("m")
        .reply("recorded")
        .build();
    run(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :record}} (fn () (llm/complete "keyless")))"#,
            sema_path(&path)
        ),
        fake,
    )
    .expect("record run should succeed");

    for mode in ["replay", "auto"] {
        let interp = Interpreter::new();
        reset_runtime_state();
        let replayed = interp
            .eval_str_compiled(&format!(
                r#"(begin
                     (llm/cassette-load "{}" {{:mode :{mode}}})
                     (llm/with-cache {{:ttl 3600}} (fn () (llm/complete "keyless"))))"#,
                sema_path(&path)
            ))
            .unwrap_or_else(|e| panic!(":{mode} without a provider: {e}"));
        assert_eq!(replayed.as_str(), Some("recorded"), ":{mode}");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn cassette_load_persists_across_separate_evaluations_and_saves_durably() {
    let path = tape_path("multi-eval-persist");
    let _ = std::fs::remove_file(&path);

    let fake = FakeProvider::builder("fake")
        .model("m")
        .reply("first answer")
        .reply("live after eject")
        .build();
    let recorder = fake.recorder();
    let interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(fake));

    // Eval 1: load cassette in :auto mode.
    interp
        .eval_str_compiled(&format!(
            r#"(llm/cassette-load "{}" {{:mode :auto}})"#,
            sema_path(&path)
        ))
        .expect("eval 1 loads cassette");

    // Eval 2: separate evaluation records through the loaded cassette.
    let ans = interp
        .eval_str_compiled(r#"(llm/complete "prompt 1" {:model "m"})"#)
        .expect("eval 2 completes through loaded cassette");
    assert_eq!(ans.as_str(), Some("first answer"));
    assert_eq!(recorder.call_count(), 1);

    // Eval 3: separate evaluation flushes durably before returning #t.
    let saved = interp
        .eval_str_compiled("(llm/cassette-save)")
        .expect("eval 3 saves cassette");
    assert_eq!(saved, sema_core::Value::bool(true));
    let on_disk =
        std::fs::read_to_string(&path).expect("tape file must already be written on disk");
    assert!(
        on_disk.contains("first answer"),
        "expected durable recording on disk, got: {on_disk}"
    );

    // Eval 4: eject removes the cassette for subsequent evaluations.
    let ejected = interp
        .eval_str_compiled("(llm/cassette-eject)")
        .expect("eval 4 ejects cassette");
    assert_eq!(ejected, sema_core::Value::bool(true));

    // Eval 5: no cassette active after eject.
    let saved_after = interp
        .eval_str_compiled("(llm/cassette-save)")
        .expect("eval 5 sees no active cassette");
    assert_eq!(saved_after, sema_core::Value::bool(false));
    let after_eject = interp
        .eval_str_compiled(r#"(llm/complete "prompt 1" {:model "m"})"#)
        .expect("eval 5 hits live provider after eject");
    assert_eq!(after_eject.as_str(), Some("live after eject"));
    assert_eq!(recorder.call_count(), 2);

    // Replay across separate evaluations in a fresh interpreter with no live provider.
    let replay_interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(
        FakeProvider::builder("fake")
            .model("m")
            .error(sema_llm::types::LlmError::Api {
                status: 500,
                message: "provider must not be called on multi-eval replay".into(),
            })
            .build(),
    ));
    replay_interp
        .eval_str_compiled(&format!(
            r#"(llm/cassette-load "{}" {{:mode :replay}})"#,
            sema_path(&path)
        ))
        .expect("replay eval 1 loads cassette");
    let replayed = replay_interp
        .eval_str_compiled(r#"(llm/complete "prompt 1" {:model "m"})"#)
        .expect("replay eval 2 serves from loaded cassette");
    assert_eq!(replayed.as_str(), Some("first answer"));

    let _ = std::fs::remove_file(&path);
}

#[test]
fn cassette_eject_clears_ambient_baseline_for_later_evaluations() {
    let path = tape_path("eject-ambient-baseline");
    let _ = std::fs::remove_file(&path);

    let interp = Interpreter::new();
    reset_runtime_state();
    sema_llm::builtins::install_cassette(sema_llm::cassette::Cassette::load(
        path.clone(),
        sema_llm::cassette::CassetteMode::Auto,
    ));

    assert_eq!(
        interp.eval_str_compiled("(llm/cassette-save)").unwrap(),
        sema_core::Value::bool(true)
    );
    assert_eq!(
        interp.eval_str_compiled("(llm/cassette-eject)").unwrap(),
        sema_core::Value::bool(true)
    );
    assert_eq!(
        interp.eval_str_compiled("(llm/cassette-save)").unwrap(),
        sema_core::Value::bool(false),
        "ambient baseline cassette must stay ejected in subsequent evaluations"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn with_cassette_and_spawned_child_load_do_not_clobber_session_cassette() {
    let session_path = tape_path("session-keep");
    let override_path = tape_path("override-keep");
    let inner_path = tape_path("inner-keep");
    let child_path = tape_path("child-keep");
    for p in [&session_path, &override_path, &inner_path, &child_path] {
        let _ = std::fs::remove_file(p);
    }

    // Record four distinct tapes.
    for (p, prompt, reply) in [
        (&session_path, "p-session", "session-ans"),
        (&override_path, "p-override", "override-ans"),
        (&inner_path, "p-inner", "inner-ans"),
        (&child_path, "p-child", "child-ans"),
    ] {
        let fake = FakeProvider::builder("fake")
            .model("m")
            .reply(reply)
            .build();
        run(
            &format!(
                r#"(llm/with-cassette "{}" {{:mode :record}}
                     (fn () (llm/complete "{}" {{:model "m"}})))"#,
                sema_path(p),
                prompt
            ),
            fake,
        )
        .expect("record fixture");
    }

    let interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(
        FakeProvider::builder("fake")
            .model("m")
            .error(sema_llm::types::LlmError::Api {
                status: 500,
                message: "provider must not be called".into(),
            })
            .build(),
    ));

    // Load session cassette at top level.
    interp
        .eval_str_compiled(&format!(
            r#"(llm/cassette-load "{}" {{:mode :replay}})"#,
            sema_path(&session_path)
        ))
        .expect("load session cassette");

    // Lexical with-cassette (even containing a nested cassette-load) must not
    // overwrite the session cassette.
    let inner = interp
        .eval_str_compiled(&format!(
            r#"(llm/with-cassette "{}" {{:mode :replay}}
                 (fn ()
                   (llm/cassette-load "{}" {{:mode :replay}})
                   (llm/complete "p-inner" {{:model "m"}})))"#,
            sema_path(&override_path),
            sema_path(&inner_path)
        ))
        .expect("inner override replays");
    assert_eq!(inner.as_str(), Some("inner-ans"));

    // Session cassette is intact in the next evaluation.
    let session1 = interp
        .eval_str_compiled(r#"(llm/complete "p-session" {:model "m"})"#)
        .expect("session cassette intact after with-cassette");
    assert_eq!(session1.as_str(), Some("session-ans"));

    // A failing with-cassette leaves the session cassette intact.
    let _ = interp
        .eval_str_compiled(&format!(
            r#"(llm/with-cassette "{}" {{:mode :replay}} (fn () (error "boom")))"#,
            sema_path(&override_path)
        ))
        .expect_err("expected failure");
    let session2 = interp
        .eval_str_compiled(r#"(llm/complete "p-session" {:model "m"})"#)
        .expect("session cassette intact after failed with-cassette");
    assert_eq!(session2.as_str(), Some("session-ans"));

    // A spawned child calling cassette-load does not mutate the root or session cassette.
    let child = interp
        .eval_str_compiled(&format!(
            r#"(async/await
                 (async/spawn
                   (fn ()
                     (llm/cassette-load "{}" {{:mode :replay}})
                     (llm/complete "p-child" {{:model "m"}}))))"#,
            sema_path(&child_path)
        ))
        .expect("child replays its own tape");
    assert_eq!(child.as_str(), Some("child-ans"));
    let session3 = interp
        .eval_str_compiled(r#"(llm/complete "p-session" {:model "m"})"#)
        .expect("session cassette intact after child cassette-load");
    assert_eq!(session3.as_str(), Some("session-ans"));

    for p in [&session_path, &override_path, &inner_path, &child_path] {
        let _ = std::fs::remove_file(p);
    }
}

#[test]
fn interpreter_drop_flushes_dirty_loaded_cassette_without_explicit_save() {
    let path = tape_path("drop-flush");
    let _ = std::fs::remove_file(&path);

    {
        let interp = Interpreter::new();
        reset_runtime_state();
        register_test_provider(Box::new(
            FakeProvider::builder("fake")
                .model("m")
                .reply("flushed-on-drop")
                .build(),
        ));
        interp
            .eval_str_compiled(&format!(
                r#"(llm/cassette-load "{}" {{:mode :record}})"#,
                sema_path(&path)
            ))
            .expect("load cassette");
        let ans = interp
            .eval_str_compiled(r#"(llm/complete "drop-prompt" {:model "m"})"#)
            .expect("record completion");
        assert_eq!(ans.as_str(), Some("flushed-on-drop"));
        // Drop `interp` without calling `(llm/cassette-save)`.
    }

    let replay_fake = FakeProvider::builder("fake")
        .model("m")
        .error(sema_llm::types::LlmError::Api {
            status: 500,
            message: "provider must not be called".into(),
        })
        .build();
    let replayed = run(
        &format!(
            r#"(llm/with-cassette "{}" {{:mode :replay}}
                 (fn () (llm/complete "drop-prompt" {{:model "m"}})))"#,
            sema_path(&path)
        ),
        replay_fake,
    )
    .expect("tape flushed on Interpreter::drop should replay offline");
    assert_eq!(replayed.as_str(), Some("flushed-on-drop"));

    let _ = std::fs::remove_file(&path);
}

#[test]
fn imperative_budget_pricing_and_last_usage_persist_across_evaluations() {
    let fake = FakeProvider::builder("fake")
        .model("custom-m")
        .reply_with_usage("ok", 1_000, 1_000)
        .build();
    let interp = Interpreter::new();
    reset_runtime_state();
    register_test_provider(Box::new(fake));

    // Separate evaluations set custom pricing and a top-level budget.
    interp
        .eval_str_compiled(r#"(llm/set-pricing "custom-m" 1000.0 1000.0)"#)
        .expect("set pricing");
    interp
        .eval_str_compiled("(llm/set-budget 5.0)")
        .expect("set budget");

    // Next evaluation makes a completion: 1000 in + 1000 out at $1000/1M = $2.00.
    interp
        .eval_str_compiled(r#"(llm/complete "hello" {:model "custom-m"})"#)
        .expect("complete");

    // Following evaluation observes persisted last-usage with custom pricing applied.
    let usage = interp
        .eval_str_compiled("(llm/last-usage)")
        .expect("read last-usage");
    let usage_map = usage.as_map_rc().expect("last-usage map");
    assert_eq!(
        usage_map
            .get(&sema_core::Value::keyword("prompt-tokens"))
            .and_then(|v| v.as_int()),
        Some(1_000)
    );
    let cost = usage_map
        .get(&sema_core::Value::keyword("cost-usd"))
        .and_then(|v| v.as_float())
        .expect("cost-usd from persisted custom pricing");
    assert!((cost - 2.0).abs() < 1e-9, "expected $2.00 cost, got {cost}");

    // Budget persists across evaluations and accumulates spend.
    let budget = interp
        .eval_str_compiled("(llm/budget-remaining)")
        .expect("read budget-remaining");
    let budget_map = budget.as_map_rc().expect("budget map");
    assert_eq!(
        budget_map
            .get(&sema_core::Value::keyword("limit"))
            .and_then(|v| v.as_float()),
        Some(5.0)
    );
    let spent = budget_map
        .get(&sema_core::Value::keyword("spent"))
        .and_then(|v| v.as_float())
        .expect("spent float");
    assert!(
        (spent - 2.0).abs() < 1e-9,
        "expected $2.00 spent, got {spent}"
    );

    // Lexical with-budget (even with an inner set-budget) does not overwrite the session budget.
    let inner_limit = interp
        .eval_str_compiled(
            "(llm/with-budget {:max-cost-usd 0.50} (fn () (llm/set-budget 0.25) (:limit (llm/budget-remaining))))",
        )
        .expect("inner with-budget");
    assert_eq!(inner_limit.as_float(), Some(0.25));
    let outer_limit = interp
        .eval_str_compiled("(:limit (llm/budget-remaining))")
        .expect("outer budget preserved");
    assert_eq!(outer_limit.as_float(), Some(5.0));

    // Clearing budget and resetting usage persist across evaluations.
    interp
        .eval_str_compiled("(llm/clear-budget)")
        .expect("clear budget");
    assert!(interp
        .eval_str_compiled("(llm/budget-remaining)")
        .expect("budget after clear")
        .is_nil());
    interp
        .eval_str_compiled("(llm/reset-usage)")
        .expect("reset usage");
    assert!(interp
        .eval_str_compiled("(llm/last-usage)")
        .expect("last-usage after reset")
        .is_nil());
}
