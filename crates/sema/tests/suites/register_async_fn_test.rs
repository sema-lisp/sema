//! Acceptance checks for `Interpreter::register_async_fn`
//! (`docs/plans/archive/2026-10-21-async-native-registration.md`): a host registers an
//! async function through the public crate only, its future runs on Sema's I/O
//! pool while the calling task suspends, and every settlement path (success,
//! host error, conversion error, cancellation, worker panic, interpreter drop)
//! leaves no runtime state behind.

#![cfg(not(target_arch = "wasm32"))]

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use sema::{Interpreter, SemaError, Value};
use tokio::sync::oneshot;

const WAIT: Duration = Duration::from_secs(5);

fn expect_one_string(args: &[Value]) -> sema::Result<String> {
    if args.len() != 1 {
        return Err(SemaError::eval("expected one string argument"));
    }
    args[0]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| SemaError::type_error("string", args[0].type_name()))
}

fn assert_runtime_quiescent(interp: &Interpreter) {
    assert_eq!(interp.runtime_live_task_count(), 0, "live tasks remain");
    assert_eq!(
        interp.runtime_resource_gate_count(),
        0,
        "resource gates remain"
    );
}

/// Sends on `tx` when dropped, so a test can observe the host future being
/// torn down on the executor.
struct DropSignal(mpsc::Sender<&'static str>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        let _ = self.0.send("dropped");
    }
}

/// Register `name` as a host function whose future never completes on its own;
/// the first receiver fires once the future starts on the pool, the second once
/// it is dropped.
fn register_forever(
    interp: &Interpreter,
    name: &str,
) -> (mpsc::Receiver<()>, mpsc::Receiver<&'static str>) {
    let (started_tx, started_rx) = mpsc::channel();
    let (dropped_tx, dropped_rx) = mpsc::channel();
    let started_tx = Mutex::new(started_tx);
    let dropped_tx = Mutex::new(dropped_tx);
    interp.register_async_fn(
        name,
        |_args| Ok(()),
        move |_: ()| {
            let _ = started_tx.lock().expect("started signal lock").send(());
            let guard = DropSignal(dropped_tx.lock().expect("drop signal lock").clone());
            async move {
                let _guard = guard;
                std::future::pending::<()>().await;
                Ok::<(), Infallible>(())
            }
        },
        |_| Ok(Value::nil()),
    );
    (started_rx, dropped_rx)
}

#[test]
fn delayed_keyword_is_built_on_the_interpreter_thread() {
    let interp = Interpreter::new();
    interp.register_async_fn(
        "host/delayed-keyword",
        expect_one_string,
        |name: String| async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            // Pollute the worker thread's interner: the keyword must still be
            // built from the owned name on the interpreter thread.
            let _ = sema::intern("register-async-unrelated-name");
            let _ = sema::intern(&name);
            Ok::<String, Infallible>(name)
        },
        |name| Ok(Value::keyword(&name)),
    );

    let value = interp
        .eval_str("(host/delayed-keyword \"ready\")")
        .expect("async host function resolves");
    assert_eq!(value, Value::keyword("ready"));
    assert_eq!(value.as_keyword().as_deref(), Some("ready"));

    // Synchronous registration keeps working beside it.
    interp.register_fn("host/square", |args| {
        let n = args[0]
            .as_int()
            .ok_or_else(|| SemaError::type_error("integer", args[0].type_name()))?;
        Ok(Value::int(n * n))
    });
    assert_eq!(
        interp
            .eval_str("(host/square 7)")
            .expect("sync host function"),
        Value::int(49)
    );
    assert_runtime_quiescent(&interp);
}

#[test]
fn pending_host_future_lets_another_sema_task_run() {
    let interp = Interpreter::new();
    let order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let release_tx = Arc::new(Mutex::new(Some(release_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));

    let waiter = Arc::clone(&release_rx);
    interp.register_async_fn(
        "host/wait",
        |_args| Ok(()),
        move |_: ()| {
            let waiter = Arc::clone(&waiter);
            async move {
                let rx = waiter
                    .lock()
                    .expect("release receiver lock")
                    .take()
                    .expect("host/wait is called once");
                tokio::time::timeout(WAIT, rx)
                    .await
                    .map_err(|_| std::io::Error::other("host/wait: no other task released it"))?
                    .map_err(|_| std::io::Error::other("release sender dropped"))?;
                Ok::<(), std::io::Error>(())
            }
        },
        |_| Ok(Value::nil()),
    );
    let marks = Arc::clone(&order);
    interp.register_fn("host/mark", move |args| {
        let label = expect_one_string(args)?;
        marks.lock().expect("order lock").push(label);
        Ok(Value::nil())
    });
    let releaser = Arc::clone(&release_tx);
    interp.register_fn("host/release", move |_| {
        if let Some(tx) = releaser.lock().expect("release sender lock").take() {
            let _ = tx.send(());
        }
        Ok(Value::nil())
    });

    let value = interp
        .eval_str(
            r#"
            (define p (async/spawn (fn () (host/mark "spawned-ran") (host/release) :done)))
            (host/wait)
            (host/mark "main-resumed")
            (async/await p)
            "#,
        )
        .expect("suspended root lets the spawned task run");
    assert_eq!(value, Value::keyword("done"));
    assert_eq!(
        *order.lock().expect("order lock"),
        vec!["spawned-ran".to_string(), "main-resumed".to_string()]
    );
    assert_runtime_quiescent(&interp);
}

#[test]
fn concurrent_calls_overlap_on_the_executor() {
    const CALLS: usize = 4;
    let interp = Interpreter::new();
    let barrier = Arc::new(tokio::sync::Barrier::new(CALLS));
    let runs = Arc::new(AtomicUsize::new(0));
    let run_counter = Arc::clone(&runs);
    interp.register_async_fn(
        "host/gate",
        |args| {
            args[0]
                .as_int()
                .ok_or_else(|| SemaError::type_error("integer", args[0].type_name()))
        },
        move |index: i64| {
            let barrier = Arc::clone(&barrier);
            run_counter.fetch_add(1, Ordering::SeqCst);
            async move {
                // Every call must be in flight at once for the barrier to open.
                tokio::time::timeout(WAIT, barrier.wait())
                    .await
                    .map_err(|_| std::io::Error::other("calls did not overlap"))?;
                Ok::<i64, std::io::Error>(index)
            }
        },
        |index| Ok(Value::int(index)),
    );

    let value = interp
        .eval_str(
            "(async/all (list (async (host/gate 1)) (async (host/gate 2))
                              (async (host/gate 3)) (async (host/gate 4))))",
        )
        .expect("four overlapping host calls");
    assert_eq!(value.to_string(), "(1 2 3 4)", "results keep input order");
    assert_eq!(runs.load(Ordering::SeqCst), CALLS);
    assert_runtime_quiescent(&interp);
}

#[test]
fn prepare_error_submits_no_job() {
    let interp = Interpreter::new();
    let runs = Arc::new(AtomicUsize::new(0));
    let run_counter = Arc::clone(&runs);
    interp.register_async_fn(
        "host/echo",
        expect_one_string,
        move |text: String| {
            run_counter.fetch_add(1, Ordering::SeqCst);
            async move { Ok::<String, Infallible>(text) }
        },
        |text| Ok(Value::string(&text)),
    );

    let error = interp
        .eval_str("(host/echo 42)")
        .expect_err("prepare rejects a non-string");
    assert!(
        matches!(error.inner(), SemaError::Type { .. }),
        "prepare's own error is raised unchanged: {error}"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0, "no job was submitted");
    assert_runtime_quiescent(&interp);
}

#[test]
fn finish_error_is_raised_unchanged() {
    let interp = Interpreter::new();
    interp.register_async_fn(
        "host/reject-on-finish",
        |_args| Ok(()),
        |_: ()| async { Ok::<(), Infallible>(()) },
        |_| Err(SemaError::type_error("keyword", "nil")),
    );
    let error = interp
        .eval_str("(host/reject-on-finish)")
        .expect_err("finish error propagates");
    assert!(
        matches!(error.inner(), SemaError::Type { .. }),
        "unexpected error: {error}"
    );
    assert_runtime_quiescent(&interp);
}

#[derive(Debug)]
struct HostFailure;

impl std::fmt::Display for HostFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("upstream refused")
    }
}

impl std::error::Error for HostFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&CAUSE)
    }
}

#[derive(Debug)]
struct Cause;

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("connection reset")
    }
}

impl std::error::Error for Cause {}

static CAUSE: Cause = Cause;

#[test]
fn host_error_is_raised_as_io_error_with_the_function_name() {
    let interp = Interpreter::new();
    interp.register_async_fn(
        "host/fail",
        |_args| Ok(()),
        |_: ()| async { Err::<(), HostFailure>(HostFailure) },
        |_| Ok(Value::nil()),
    );

    let error = interp
        .eval_str("(host/fail)")
        .expect_err("host error propagates");
    assert!(
        matches!(error.inner(), SemaError::Io(message) if message == "host/fail: upstream refused: connection reset"),
        "unexpected error: {error}"
    );

    // Catchable from Sema with the :io classification.
    let caught = interp
        .eval_str("(try (host/fail) (catch e (list (:type e) (:message e))))")
        .expect("try/catch observes the host error");
    assert_eq!(
        caught.to_string(),
        "(:io \"host/fail: upstream refused: connection reset\")"
    );
    assert_runtime_quiescent(&interp);
}

#[test]
fn macro_transformer_cannot_call_an_async_native() {
    let interp = Interpreter::new();
    let runs = Arc::new(AtomicUsize::new(0));
    let run_counter = Arc::clone(&runs);
    interp.register_async_fn(
        "host/delayed-keyword",
        expect_one_string,
        move |name: String| {
            run_counter.fetch_add(1, Ordering::SeqCst);
            async move { Ok::<String, Infallible>(name) }
        },
        |name| Ok(Value::keyword(&name)),
    );
    interp
        .eval_str("(defmacro expand-async () (host/delayed-keyword \"x\"))")
        .expect("register transformer");

    let error = interp
        .eval_str("(expand-async)")
        .expect_err("expansion cannot suspend");
    assert!(
        error
            .to_string()
            .contains("host/delayed-keyword: async host function cannot run here"),
        "unexpected error: {error}"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0, "no job was admitted");
    assert_runtime_quiescent(&interp);
}

#[test]
fn with_timeout_cancels_and_drops_the_host_future() {
    let interp = Interpreter::new();
    let (_started, dropped) = register_forever(&interp, "host/forever");

    let error = interp
        .eval_str("(async/with-timeout 20 (fn () (host/forever)))")
        .expect_err("deadline wins");
    assert!(
        !matches!(error.inner(), SemaError::Io(_)),
        "cancellation must not read as a host error: {error}"
    );
    let caught = interp
        .eval_str("(try (async/with-timeout 20 (fn () (host/forever))) (catch e (:type e)))")
        .expect("timeout condition is catchable");
    assert_eq!(
        caught,
        Value::keyword("timeout"),
        "timeout classification, not a host error"
    );
    assert_eq!(
        dropped.recv_timeout(WAIT),
        Ok("dropped"),
        "cancel signal drops the host future"
    );
    assert_runtime_quiescent(&interp);
}

#[test]
fn async_cancel_settles_the_task_and_drops_the_host_future() {
    let interp = Interpreter::new();
    let (started, dropped) = register_forever(&interp, "host/forever");
    let weak_bindings = std::rc::Rc::downgrade(&interp.global_env().bindings);

    interp
        .eval_str("(define p (async (host/forever))) (async/sleep 1)")
        .expect("spawned task parks on the host future");
    started
        .recv_timeout(WAIT)
        .expect("host future started on the pool");
    let value = interp
        .eval_str("(async/cancel p) (try (async/await p) (catch e (:type e)))")
        .expect("awaiting a cancelled promise is catchable");
    assert_eq!(value, Value::keyword("cancelled"));
    assert_eq!(dropped.recv_timeout(WAIT), Ok("dropped"));
    assert_runtime_quiescent(&interp);
    drop(interp);
    assert_eq!(
        weak_bindings.strong_count(),
        0,
        "collection after cancellation releases the interpreter graph"
    );
}

#[cfg(panic = "unwind")]
#[test]
fn host_future_panic_is_an_error_not_an_abort() {
    let interp = Interpreter::new();
    interp.register_async_fn(
        "host/panic",
        |_args| Ok(()),
        |_: ()| async {
            if std::hint::black_box(true) {
                panic!("host future exploded");
            }
            Ok::<(), Infallible>(())
        },
        |_| Ok(Value::nil()),
    );

    let error = interp
        .eval_str("(host/panic)")
        .expect_err("panic surfaces as an error");
    assert!(
        error.to_string().contains("host/panic: worker panicked"),
        "unexpected error: {error}"
    );
    assert_runtime_quiescent(&interp);
}

#[test]
fn interpreter_drop_cancels_a_pending_cooperative_future() {
    let dropped;
    let elapsed;
    let weak_bindings = {
        let interp = Interpreter::new();
        let started;
        (started, dropped) = register_forever(&interp, "host/forever");
        interp
            .eval_str("(define p (async (host/forever))) (async/sleep 1)")
            .expect("spawned task parks on the host future");
        started
            .recv_timeout(WAIT)
            .expect("host future started on the pool");
        let weak = std::rc::Rc::downgrade(&interp.global_env().bindings);
        let start = Instant::now();
        drop(interp);
        elapsed = start.elapsed();
        weak
    };
    assert_eq!(dropped.recv_timeout(WAIT), Ok("dropped"));
    assert!(
        elapsed < Duration::from_secs(2),
        "cooperative future is torn down before the shutdown deadline: {elapsed:?}"
    );
    assert_eq!(
        weak_bindings.strong_count(),
        0,
        "no adapter capture keeps the interpreter graph alive"
    );
}

#[test]
fn interpreter_drop_returns_within_deadline_for_a_blocking_future() {
    let interp = Interpreter::new();
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (finished_tx, finished_rx) = mpsc::channel::<()>();
    let started_tx = Mutex::new(started_tx);
    let finished_tx = Mutex::new(finished_tx);
    interp.register_async_fn(
        "host/block",
        |_args| Ok(()),
        move |_: ()| {
            let started = started_tx.lock().expect("started lock").clone();
            let finished = finished_tx.lock().expect("finished lock").clone();
            async move {
                let _ = started.send(());
                // Not cancel-safe: blocks until done and ignores the drop request.
                tokio::task::block_in_place(|| std::thread::sleep(Duration::from_secs(3)));
                let _ = finished.send(());
                Ok::<(), Infallible>(())
            }
        },
        |_| Ok(Value::nil()),
    );
    interp
        .eval_str("(define p (async (host/block))) (async/sleep 1)")
        .expect("spawned task parks on the host future");
    started_rx
        .recv_timeout(WAIT)
        .expect("host future started on the pool");

    let start = Instant::now();
    drop(interp);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "drop does not join a non-cooperative future: {elapsed:?}"
    );
    assert_eq!(
        finished_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty),
        "future was still blocked at drop"
    );
    assert_eq!(
        finished_rx.recv_timeout(WAIT),
        Ok(()),
        "detached job completes on the pool without a runtime slot"
    );
}

#[test]
fn completed_calls_release_the_interpreter_graph() {
    let weak_bindings = {
        let interp = Interpreter::new();
        interp.register_async_fn(
            "host/echo",
            expect_one_string,
            |text: String| async move { Ok::<String, Infallible>(text) },
            |text| Ok(Value::string(&text)),
        );
        interp
            .eval_str("(define kept (host/echo \"kept-until-drop\"))")
            .expect("completed call");
        assert_runtime_quiescent(&interp);
        std::rc::Rc::downgrade(&interp.global_env().bindings)
    };
    assert_eq!(weak_bindings.strong_count(), 0);
}

#[test]
fn prepare_and_finish_run_on_the_interpreter_thread_and_run_on_the_pool() {
    let interp = Interpreter::new();
    let main_thread = std::thread::current().id();
    type Seen = Arc<Mutex<Vec<(&'static str, std::thread::ThreadId, Option<String>)>>>;
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let in_prepare = Arc::clone(&seen);
    let in_run = Arc::clone(&seen);
    let in_finish = Arc::clone(&seen);
    interp.register_async_fn(
        "host/where",
        move |_args| {
            in_prepare.lock().expect("seen lock").push((
                "prepare",
                std::thread::current().id(),
                std::thread::current().name().map(str::to_owned),
            ));
            Ok(())
        },
        move |_: ()| {
            let in_run = Arc::clone(&in_run);
            async move {
                in_run.lock().expect("seen lock").push((
                    "run",
                    std::thread::current().id(),
                    std::thread::current().name().map(str::to_owned),
                ));
                Ok::<(), Infallible>(())
            }
        },
        move |_| {
            in_finish.lock().expect("seen lock").push((
                "finish",
                std::thread::current().id(),
                std::thread::current().name().map(str::to_owned),
            ));
            Ok(Value::nil())
        },
    );

    interp.eval_str("(host/where)").expect("call completes");
    let seen = seen.lock().expect("seen lock").clone();
    assert_eq!(
        seen.iter().map(|(step, _, _)| *step).collect::<Vec<_>>(),
        vec!["prepare", "run", "finish"]
    );
    assert_eq!(
        seen[0].1, main_thread,
        "prepare runs on the interpreter thread"
    );
    assert_eq!(
        seen[2].1, main_thread,
        "finish runs on the interpreter thread"
    );
    assert_ne!(
        seen[1].1, main_thread,
        "run executes off the interpreter thread"
    );
    assert!(
        seen[1]
            .2
            .as_deref()
            .is_some_and(|name| name.starts_with("sema-io-")),
        "run executes on Sema's process-wide pool, got thread {:?}",
        seen[1].2
    );
    assert_runtime_quiescent(&interp);
}

#[test]
fn apply_and_map_reach_the_suspending_path() {
    let interp = Interpreter::new();
    interp.register_async_fn(
        "host/shout",
        expect_one_string,
        |text: String| async move {
            tokio::task::yield_now().await;
            Ok::<String, Infallible>(text.to_uppercase())
        },
        |text| Ok(Value::string(&text)),
    );

    assert_eq!(
        interp
            .eval_str("(apply host/shout (list \"a\"))")
            .expect("apply takes the cooperative call path"),
        Value::string("A")
    );
    assert_eq!(
        interp
            .eval_str("(map host/shout (list \"b\" \"c\"))")
            .expect("map drives the suspending callback cooperatively")
            .to_string(),
        "(\"B\" \"C\")"
    );
    assert_runtime_quiescent(&interp);
}
