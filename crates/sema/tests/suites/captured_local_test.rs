//! A captured local has one value. The function that defines it and every
//! closure over it must see each other's `set!`, also after a closure has been
//! stored in a longer-lived object or handed to another VM.
//!
//! Such a handoff changes the captured cell from `Open` to `Tracked`: the cell
//! then owns the value, and the defining frame still reads its stack slot.

use std::num::NonZeroUsize;

use sema_core::{intern, NativeFn, SemaError, Value};
use sema_eval::Interpreter;

fn ints(values: &[i64]) -> Value {
    Value::list(values.iter().copied().map(Value::int).collect())
}

eval_tests! {
    stored_closure_write_reaches_defining_function: r#"
        (let ((x 0) (a (mutable-array/new)))
          (let ((f (fn () (set! x (+ x 1)) x)))
            (mutable-array/push! a f)
            (f)
            ((mutable-array/get a 0))
            x))"# => Value::int(2),

    defining_function_write_reaches_stored_closure: r#"
        (let ((x 0) (a (mutable-array/new)))
          (let ((f (fn () x)))
            (mutable-array/push! a f)
            (set! x 7)
            (list (f) ((mutable-array/get a 0)))))"# => ints(&[7, 7]),

    alternating_writes_lose_no_update: r#"
        (let ((x 0) (a (mutable-array/new)))
          (let ((f (fn () (set! x (+ x 1)))))
            (mutable-array/push! a f)
            (f)
            (set! x (* x 10))
            (f)
            (set! x (* x 10))
            (f)
            x))"# => Value::int(111),

    closure_reads_defining_function_write_that_follows_its_own: r#"
        (let ((x 0) (a (mutable-array/new)))
          (let ((f (fn (n) (set! x (+ x n)) x)))
            (mutable-array/push! a f)
            (f 1)
            (set! x (+ x 4))
            (list (f 1) x)))"# => ints(&[6, 6]),

    stored_in_mutable_cell: r#"
        (let ((x 0) (c (mutable-cell/new nil)))
          (let ((f (fn () (set! x (+ x 1)))))
            (mutable-cell/set! c f)
            (f)
            ((mutable-cell/get c))
            x))"# => Value::int(2),

    captured_parameter: r#"
        ((fn (x)
           (let ((a (mutable-array/new)) (f (fn () (set! x (+ x 1)))))
             (mutable-array/push! a f)
             (f)
             (f)
             x))
         5)"# => Value::int(7),

    // Slots 0 to 3 use the one-byte load and store opcodes, so the captured
    // local is placed in slot 6 here.
    captured_local_above_the_short_opcode_slots: r#"
        ((fn (p0 p1 p2 p3 p4 p5 x)
           (let ((a (mutable-array/new)) (f (fn () (set! x (+ x 1)))))
             (mutable-array/push! a f)
             (f)
             (set! x (* x 10))
             (f)
             (list p0 p1 p2 p3 p4 p5 x)))
         0 1 2 3 4 5 6)"# => ints(&[0, 1, 2, 3, 4, 5, 71]),

    two_closures_share_one_local: r#"
        (let ((x 0) (a (mutable-array/new)))
          (let ((inc (fn () (set! x (+ x 1))))
                (get (fn () x)))
            (mutable-array/push! a inc)
            (inc)
            (let ((first (list x (get))))
              (set! x 20)
              (inc)
              (append first (list x (get))))))"# => ints(&[1, 1, 21, 21]),

    closure_created_after_the_store: r#"
        (let ((x 0) (a (mutable-array/new)))
          (mutable-array/push! a (fn () x))
          (let ((inc (fn () (set! x (+ x 1)))))
            (inc)
            (list x ((mutable-array/get a 0)))))"# => ints(&[1, 1]),

    nested_closure_created_by_stored_closure: r#"
        (let ((x 0) (a (mutable-array/new)))
          (let ((make (fn () (fn () (set! x (+ x 1))))))
            (mutable-array/push! a make)
            ((make))
            (((mutable-array/get a 0)))
            x))"# => Value::int(2),

    write_from_two_function_levels_down: r#"
        (let ((x 0) (a (mutable-array/new)))
          (let ((outer (fn () (let ((inner (fn () (set! x (+ x 1))))) (inner) x))))
            (mutable-array/push! a outer)
            (list (outer) x)))"# => ints(&[1, 1]),

    // The callee frames between the write and the defining frame each have
    // their own captured local, so the write must select the right frame.
    recursion_writes_only_its_own_frame: r#"
        (let ((a (mutable-array/new)))
          (define (walk n parent)
            (let ((x (* n 100)))
              (let ((f (fn () (set! x (+ x 1)))))
                (mutable-array/push! a f)
                (parent)
                (if (= n 0)
                  (list x)
                  (let ((below (walk (- n 1) f)))
                    (cons x below))))))
          (walk 3 (fn () nil)))"# => ints(&[301, 201, 101, 0]),

    do_loop_stores_one_closure_per_iteration: r#"
        (let ((x 0) (a (mutable-array/new)))
          (do ((i 0 (+ i 1))) ((= i 3) x)
            (mutable-array/push! a (fn () (set! x (+ x 1))))
            ((mutable-array/get a i))))"# => Value::int(3),

    do_loop_condition_reads_the_captured_local: r#"
        (let ((x 0) (turns 0) (a (mutable-array/new)))
          (let ((f (fn () (set! x (+ x 1)))))
            (mutable-array/push! a f)
            (do () ((or (= x 4) (= turns 50)) (list x turns))
              (f)
              (set! turns (+ turns 1)))))"# => ints(&[4, 4]),

    named_let_loop_variable: r#"
        (let ((a (mutable-array/new)))
          (let loop ((i 0) (seen (list)))
            (if (>= i 6)
              seen
              (let ((f (fn () (set! i (+ i 1)))))
                (mutable-array/push! a f)
                (f)
                (loop (+ i 1) (append seen (list i)))))))"# => ints(&[1, 3, 5]),

    write_before_a_caught_error_is_kept: r#"
        (let ((x 0) (a (mutable-array/new)))
          (let ((f (fn () (set! x (+ x 1)) (error "stop"))))
            (mutable-array/push! a f)
            (try (f) (catch e nil))
            (try (f) (catch e nil))
            x))"# => Value::int(2),

    // The cell outlives its frame. After the frame exits, only the closures
    // hold the value.
    stored_closures_keep_sharing_after_the_function_returns: r#"
        (let ((a (mutable-array/new)))
          ((fn ()
             (let ((x 0))
               (let ((inc (fn () (set! x (+ x 1)))) (get (fn () x)))
                 (mutable-array/push! a inc)
                 (mutable-array/push! a get)
                 (inc)
                 (set! x (+ x 10))
                 nil))))
          ((mutable-array/get a 0))
          ((mutable-array/get a 1)))"# => Value::int(12),

    direct_call_after_higher_order_call: r#"
        (let ((x 0))
          (let ((f (fn (y) (set! x (+ x y)))))
            (for-each f (list 1 2))
            (f 10)
            (list x (begin (map f (list 100)) x))))"# => ints(&[13, 113]),

    stored_closure_then_higher_order_call: r#"
        (let ((x 0) (a (mutable-array/new)))
          (let ((f (fn (y) (set! x (+ x y)))))
            (mutable-array/push! a f)
            (f 1)
            (for-each f (list 10 20))
            (f 100)
            x))"# => Value::int(131),

    direct_call_after_spawned_task_wrote: r#"
        (let ((x 0))
          (let ((f (fn () (set! x (+ x 1)))))
            (let ((p (async/spawn (fn () (f) (set! x (+ x 10))))))
              (async/await p)
              (f)
              x)))"# => Value::int(12),

    direct_call_before_spawned_task_reads: r#"
        (let ((x 0))
          (let ((f (fn () (set! x (+ x 1)))))
            (let ((p (async/spawn (fn () (f) x))))
              (f)
              (set! x (* x 10))
              (list (async/await p) x))))"# => ints(&[11, 11]),

    stored_closure_runs_later_in_a_spawned_task: r#"
        (let ((x 0) (a (mutable-array/new)))
          (let ((f (fn () (set! x (+ x 1)) x)))
            (mutable-array/push! a f)
            (f)
            (let ((p (async/spawn (fn () (async/sleep 1) ((mutable-array/get a 0))))))
              (f)
              (list (async/await p) x))))"# => ints(&[3, 3]),
}

const COUNTER: &str = r#"
    (define (run)
      (let ((x 0) (a (mutable-array/new)))
        (let ((f (fn () (set! x (+ x 1)) x)))
          (mutable-array/push! a f)
          (f)
          ((mutable-array/get a 0))
          x)))"#;

/// A host call outside a runtime quantum (`invokeGlobal` in the browser).
#[test]
fn host_call_sees_stored_closure_writes() {
    let interp = Interpreter::new();
    interp.eval_str_compiled(COUNTER).expect("define run");
    let run = interp.global_env.get(intern("run")).expect("run is bound");

    let result = sema_eval::call_value(&interp.ctx, &run, &[]).expect("run succeeds");

    assert_eq!(result, Value::int(2));
}

/// Closures the host keeps and calls after the defining function returned
/// (`invokeCallback` in the browser). Each call runs on a new VM.
#[test]
fn host_callbacks_share_the_local_after_the_function_returned() {
    let interp = Interpreter::new();
    let callbacks = interp
        .eval_str_compiled(
            r#"(let ((x 0) (a (mutable-array/new)))
                 (let ((inc (fn () (set! x (+ x 1)))) (get (fn () x)))
                   (mutable-array/push! a inc)
                   (inc)
                   (set! x (+ x 10))
                   (list inc get)))"#,
        )
        .expect("closures are created");
    let callbacks = callbacks.as_list().expect("a list of closures").to_vec();

    sema_eval::call_value(&interp.ctx, &callbacks[0], &[]).expect("inc succeeds");

    assert_eq!(
        sema_eval::call_value(&interp.ctx, &callbacks[1], &[]).expect("get succeeds"),
        Value::int(12)
    );
}

/// A host function that calls a Sema closure while an evaluation is running,
/// as a browser render callback does. The closure runs on another VM and writes
/// a local of the function that is waiting for the host function.
#[test]
fn nested_host_call_write_reaches_the_waiting_function() {
    let interp = Interpreter::new();
    interp.global_env.set(
        intern("host/call"),
        Value::native_fn(NativeFn::with_ctx("host/call", |ctx, args| {
            let task_context = ctx
                .task_context()
                .ok_or_else(|| SemaError::eval("host/call needs a running task"))?;
            sema_vm::call_value_restricted(
                ctx,
                task_context,
                args[0].clone(),
                Vec::new(),
                sema_vm::RestrictedRunPolicy {
                    operation: "test host call",
                    suspension_error: "test host call cannot suspend",
                    instruction_limit: NonZeroUsize::new(10_000).expect("nonzero"),
                    transition_limit: NonZeroUsize::new(100).expect("nonzero"),
                    deadline: None,
                    cancellation: Default::default(),
                },
            )
        })),
    );

    let result = interp
        .eval_str_compiled(
            r#"(let ((x 0) (a (mutable-array/new)))
                 (let ((f (fn () (set! x (+ x 1)))))
                   (mutable-array/push! a f)
                   (host/call f)
                   (set! x (* x 10))
                   (host/call f)
                   x))"#,
        )
        .expect("evaluation succeeds");

    assert_eq!(result, Value::int(11));
}
