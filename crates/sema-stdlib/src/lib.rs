#![allow(clippy::mutable_key_type, clippy::cloned_ref_to_slice_refs)]
#[cfg(not(target_arch = "wasm32"))]
mod archive;
mod arithmetic;
mod async_ops;
mod bitwise;
mod bytevector;
mod comparison;
mod context;
mod crypto;
/// Lower the per-input byte cap for the hashing/base64 ops under a runtime quantum
/// (clamped to the hard ceiling), or clear the override with `None`. The B9 seam
/// for the crypto cap-boundary regression.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use crypto::set_crypto_input_byte_cap_override;
mod csv_ops;
/// Lower the per-input byte cap for `csv/parse`(`-maps`) under a runtime quantum
/// (clamped to the hard ceiling), or clear the override with `None`. The B9 seam
/// the csv cap-boundary regression drives without a multi-megabyte input.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use csv_ops::set_csv_input_byte_cap_override;
mod datetime;
mod diff;
#[cfg(not(target_arch = "wasm32"))]
mod event;
#[cfg(not(target_arch = "wasm32"))]
mod fs_watch;
#[cfg(not(target_arch = "wasm32"))]
mod git;
/// Lower the per-pipe output-byte cap for offloaded `git/*` calls (clamped to
/// the hard ceiling), or clear the override with `None`. The seam the git-async
/// over-cap regression drives without a multi-megabyte fixture.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use git::set_git_max_output_bytes_override;
#[cfg(not(target_arch = "wasm32"))]
mod http;
#[cfg(not(target_arch = "wasm32"))]
mod io;
/// Test/observation hooks for the canonical quarantined-bounded file operations
/// (Task 05 R08A): the in-flight overlap gauge and the pre-dispatch cap/delay
/// knobs used by the resource-contract tests.
#[cfg(not(target_arch = "wasm32"))]
pub use io::{
    fs_current_inflight, fs_peak_inflight, reset_fs_inflight, set_fs_byte_cap, set_fs_list_cap,
    set_fs_test_delay_ms, FS_BYTE_CAP_DEFAULT, FS_LIST_CAP_DEFAULT,
};
/// Terminal raw-mode restore observability, used by the R08C stdin/TTY guard
/// regression tests to assert the cancel/teardown restore path fires exactly
/// once without a controlling terminal.
#[cfg(unix)]
#[doc(hidden)]
pub use io::{reset_tty_restore_count, set_tty_force_capture_for_test, tty_restore_count};
pub(crate) mod json;
#[cfg(not(target_arch = "wasm32"))]
mod kv;
/// Lower the per-thread `kv/open`/`kv/set` store bounds (clamped to the hard
/// ceilings), or clear the override with `None`. The bounded-store seam for
/// advanced callers and the regression suite.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use kv::set_kv_bounds_override;
mod list;
mod map;
#[cfg(not(target_arch = "wasm32"))]
mod memory;
/// Lower the per-input byte cap for `diff/*` under a runtime quantum (clamped to
/// the hard ceiling), or clear the override with `None`. The B8 seam the diff
/// cap-boundary regression drives without a multi-megabyte input.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use diff::set_diff_input_byte_cap_override;
/// Point the `memory/*` sidecar base dir somewhere hermetic (normally
/// `./.sema/memory`), or clear the override with `None`. The regression
/// suite's isolation seam.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use memory::set_memory_base_dir_override;
/// Lower the per-thread `memory/*` sidecar/turn byte caps (clamped to the hard
/// ceilings), or clear the override with `None`.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use memory::set_memory_bounds_override;
/// Make the NEXT `memory/*` flush write a partial prefix and fail — the
/// partial-write rollback seam for the regression suite. One-shot.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use memory::set_memory_flush_partial_fail_override;
#[cfg(not(target_arch = "wasm32"))]
mod markup;
/// Lower the per-input byte cap for the `html/*` and `markdown/*` ops under a
/// runtime quantum (clamped to the hard ceiling), or clear the override with
/// `None`. The B9 seam the html cap-boundary regression drives without a
/// multi-megabyte input.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use markup::set_markup_input_byte_cap_override;
mod math;
mod meta;
mod mutable;
mod otel;
#[cfg(not(target_arch = "wasm32"))]
mod pdf;
mod pio;
mod predicates;
#[cfg(not(target_arch = "wasm32"))]
mod proc;
#[cfg(not(target_arch = "wasm32"))]
mod pty;
mod reflect;
mod regex_ops;
/// Shared reference glue for offloading an I/O op onto the unified-runtime
/// executor as a structural `NativeOutcome::Suspend` (http, git, sqlite, …).
#[cfg(not(target_arch = "wasm32"))]
mod runtime_offload;
mod secret;
/// Lower the per-input byte cap for the secret/PII ops under a runtime quantum
/// (clamped to the hard ceiling), or clear the override with `None`. The B8 seam
/// the secret/PII cap-boundary regression drives without a multi-megabyte input.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use secret::set_secret_input_byte_cap_override;
#[cfg(not(target_arch = "wasm32"))]
mod serial;
#[cfg(not(target_arch = "wasm32"))]
mod server;
#[cfg(not(target_arch = "wasm32"))]
mod sqlite;
/// Lower the per-call `db/query`/`db/tables` result caps (clamped to the hard
/// ceilings) on this thread, or clear the override with `None`. The bounded-
/// result seam for advanced callers and the regression suite.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use sqlite::set_db_result_caps_override;
mod stream;

/// Inject a per-op delay into the file-stream checkout worker (milliseconds).
/// Test hook only, mirroring [`set_fs_test_delay_ms`]; lets a cancellation
/// regression cancel a regular-file read while its worker is still occupied.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use stream::set_stream_checkout_test_delay_ms;

/// Read one source line through the process-wide stdin coordinator.
///
/// This is an internal integration seam for the native headless REPL. Keeping
/// source acquisition behind the same owner as runtime stdin operations lets a
/// form such as `(read-line)` consume the bytes immediately following it.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub fn read_coordinated_stdin_source_line() -> Result<Option<String>, sema_core::SemaError> {
    stream::stdin_source_line_value("headless REPL")
}
mod string;
#[cfg(not(target_arch = "wasm32"))]
mod system;
#[cfg(all(not(target_arch = "wasm32"), unix))]
#[doc(hidden)]
pub use system::mark_sigwinch_pending_for_test;
#[cfg(not(target_arch = "wasm32"))]
mod terminal;
/// Live spinner render-thread gauge (B6 R19), used by the spinner lifecycle
/// regression to assert interpreter teardown leaves no live spinner thread.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use terminal::spinner_live_thread_count;
mod text;
mod toml_ops;
mod typed_array;
#[cfg(not(target_arch = "wasm32"))]
mod workflow;
#[cfg(not(target_arch = "wasm32"))]
pub mod workflow_check;
#[cfg(not(target_arch = "wasm32"))]
pub mod workflow_mcp;
#[cfg(not(target_arch = "wasm32"))]
mod ws;

#[cfg(not(target_arch = "wasm32"))]
use sema_core::Caps;
use sema_core::{Env, Sandbox, Value};

/// Strip ANSI escape sequences from `s`: full CSI (`ESC[ … final-byte`), OSC
/// (`ESC] … BEL|ST`), and other two-char escapes. Shared by `term/strip`,
/// `string/width`, and `string/wrap` so display-width math ignores styling.
/// Upper bound on the element count an eager bulk constructor (`range`,
/// `iota`, `list/repeat`, `string/repeat`, ...) will allocate in one call.
/// Without it `(range 0 5000000000000)` aborts the whole process with an
/// out-of-memory error instead of raising a catchable `SemaError`.
pub(crate) const MAX_BULK_ELEMENTS: usize = 100_000_000;

/// Reject a bulk allocation of `count` elements above `MAX_BULK_ELEMENTS`.
pub(crate) fn check_bulk_len(func: &str, count: usize) -> Result<(), sema_core::SemaError> {
    if count > MAX_BULK_ELEMENTS {
        return Err(sema_core::SemaError::eval(format!(
            "{func}: {count} elements exceeds the limit of {MAX_BULK_ELEMENTS}"
        ))
        .with_hint("build large sequences lazily (stream/*) or in chunks"));
    }
    Ok(())
}

/// Length of the escape at the start of `s`, including its terminator.
/// An unfinished escape consumes the remaining input, as in `term/strip`.
pub(crate) fn ansi_escape_len(s: &str) -> usize {
    let mut chars = s.chars();
    if chars.next() != Some('\x1b') {
        return 0;
    }
    match chars.next() {
        // CSI: ESC [ (params/intermediates) final-byte in 0x40..=0x7E.
        Some('[') => {
            for inner in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&inner) {
                    break;
                }
            }
        }
        // OSC: ESC ] … terminated by BEL (0x07) or ST (ESC \).
        Some(']') => {
            while let Some(inner) = chars.next() {
                if inner == '\x07' {
                    break;
                }
                if inner == '\x1b' {
                    if chars.as_str().starts_with('\\') {
                        chars.next();
                    }
                    break;
                }
            }
        }
        // Other two-char escapes (ESC 7, ESC 8, …): drop the byte after ESC.
        _ => {}
    }
    s.len() - chars.as_str().len()
}

pub(crate) enum AnsiPart<'a> {
    Text(&'a str),
    Escape(&'a str),
}

/// Split terminal text without separating the bytes of an escape sequence.
pub(crate) fn ansi_parts(mut s: &str) -> impl Iterator<Item = AnsiPart<'_>> {
    std::iter::from_fn(move || {
        if s.is_empty() {
            return None;
        }
        let escape_len = ansi_escape_len(s);
        let len = if escape_len == 0 {
            s.find('\x1b').unwrap_or(s.len())
        } else {
            escape_len
        };
        let (part, rest) = s.split_at(len);
        s = rest;
        Some(if escape_len == 0 {
            AnsiPart::Text(part)
        } else {
            AnsiPart::Escape(part)
        })
    })
}

pub(crate) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for part in ansi_parts(s) {
        if let AnsiPart::Text(text) = part {
            out.push_str(text);
        }
    }
    out
}

pub fn register_stdlib(env: &Env, sandbox: &Sandbox) {
    #[cfg(target_arch = "wasm32")]
    let _ = sandbox;

    // Install THE process-wide I/O pool behind the sema-core executor seam
    // (ADR #69) so every offloading builtin below reaches one pool. Idempotent.
    #[cfg(not(target_arch = "wasm32"))]
    sema_io::install();

    arithmetic::register(env);
    comparison::register(env);
    context::register(env);
    list::register(env);
    string::register(env);
    predicates::register(env);
    map::register(env);
    #[cfg(not(target_arch = "wasm32"))]
    io::register(env, sandbox);
    math::register(env);
    #[cfg(not(target_arch = "wasm32"))]
    system::register(env, sandbox);
    json::register(env);
    toml_ops::register(env);
    meta::register(env);
    otel::register(env);
    regex_ops::register(env);
    #[cfg(not(target_arch = "wasm32"))]
    http::register(env, sandbox);
    #[cfg(not(target_arch = "wasm32"))]
    server::register(env, sandbox);
    #[cfg(not(target_arch = "wasm32"))]
    ws::register(env, sandbox);
    bitwise::register(env);
    crypto::register(env);
    mutable::register(env);
    datetime::register(env);
    csv_ops::register(env);
    bytevector::register(env);
    #[cfg(not(target_arch = "wasm32"))]
    terminal::register(env);
    text::register(env);
    stream::register(env);
    pio::register(env);
    typed_array::register(env);
    // Agent/TUI host primitives (issue #53, wave 2)
    secret::register(env);
    diff::register(env, sandbox);
    reflect::register(env, sandbox);
    #[cfg(not(target_arch = "wasm32"))]
    {
        proc::register(env, sandbox);
        pty::register(env, sandbox);
        event::register(env);
        git::register(env, sandbox);
        archive::register(env, sandbox);
        markup::register(env);
        fs_watch::register(env, sandbox);
    }
    #[cfg(not(target_arch = "wasm32"))]
    workflow::register(env);
    async_ops::register(env);
    #[cfg(not(target_arch = "wasm32"))]
    stream::register_io(env, sandbox);
    #[cfg(not(target_arch = "wasm32"))]
    kv::register(env, sandbox);
    #[cfg(not(target_arch = "wasm32"))]
    memory::register(env, sandbox);
    #[cfg(not(target_arch = "wasm32"))]
    pdf::register(env, sandbox);
    #[cfg(not(target_arch = "wasm32"))]
    sqlite::register(env, sandbox);
    #[cfg(not(target_arch = "wasm32"))]
    serial::register(env, sandbox);
}

#[cfg(not(target_arch = "wasm32"))]
fn register_fn_gated(
    env: &Env,
    sandbox: &Sandbox,
    cap: Caps,
    name: &str,
    f: impl Fn(&[Value]) -> Result<Value, sema_core::SemaError> + 'static,
) {
    if sandbox.is_unrestricted() {
        register_fn(env, name, f);
    } else {
        let sandbox = sandbox.clone();
        let fn_name = name.to_string();
        register_fn(env, name, move |args| {
            sandbox.check(cap, &fn_name)?;
            f(args)
        });
    }
}

/// Like [`register_fn_gated`], but the body also receives the evaluator
/// [`EvalContext`] on both the sync and runtime paths (via
/// [`NativeFn::with_ctx`](sema_core::NativeFn::with_ctx)). Used by resource
/// registries (`proc/spawn`, `pty/spawn`) that must register an
/// interpreter-teardown hook against the owning interpreter's context the first
/// time they create a live OS resource, so a spawned-but-never-closed child is
/// reaped on interpreter drop (C6). The body cannot structurally suspend — these
/// creation ops are synchronous even inside a runtime quantum.
#[cfg(not(target_arch = "wasm32"))]
fn register_fn_gated_ctx(
    env: &Env,
    sandbox: &Sandbox,
    cap: Caps,
    name: &str,
    f: impl Fn(&sema_core::EvalContext, &[Value]) -> Result<Value, sema_core::SemaError> + 'static,
) {
    if sandbox.is_unrestricted() {
        env.set(
            sema_core::intern(name),
            Value::native_fn(sema_core::NativeFn::with_ctx(name, f)),
        );
    } else {
        let sandbox = sandbox.clone();
        let fn_name = name.to_string();
        env.set(
            sema_core::intern(name),
            Value::native_fn(sema_core::NativeFn::with_ctx(name, move |ctx, args| {
                sandbox.check(cap, &fn_name)?;
                f(ctx, args)
            })),
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn register_fn_path_gated(
    env: &Env,
    sandbox: &Sandbox,
    cap: Caps,
    name: &str,
    path_args: &[usize],
    f: impl Fn(&[Value]) -> Result<Value, sema_core::SemaError> + 'static,
) {
    if sandbox.is_unrestricted() {
        register_fn(env, name, f);
    } else {
        let sandbox = sandbox.clone();
        let fn_name = name.to_string();
        let path_indices: Vec<usize> = path_args.to_vec();
        register_fn(env, name, move |args| {
            sandbox.check(cap, &fn_name)?;
            for &idx in &path_indices {
                if let Some(val) = args.get(idx) {
                    if let Some(p) = val.as_str() {
                        sandbox.check_path(p, &fn_name)?;
                    }
                }
            }
            f(args)
        });
    }
}

/// Like [`register_fn_path_gated`], but the op body speaks the runtime native
/// ABI (`NativeResult`) so its `in_runtime_quantum` branch can return a
/// `NativeOutcome::Suspend` (an external-wait offload) directly. The sandbox
/// capability + path checks are applied identically, then the checked body is
/// exposed under both ABIs: the runtime callback returns the body's structural
/// `NativeOutcome`, and the synchronous value callback unwraps a plain `Return`
/// when no runtime quantum is active.
#[cfg(not(target_arch = "wasm32"))]
fn register_runtime_fn_path_gated(
    env: &Env,
    sandbox: &Sandbox,
    cap: Caps,
    name: &str,
    path_args: &[usize],
    f: impl Fn(&[Value]) -> sema_core::runtime::NativeResult + 'static,
) {
    use sema_core::runtime::NativeOutcome;
    type RuntimeFnBody = dyn Fn(&[Value]) -> sema_core::runtime::NativeResult;
    let checked: std::rc::Rc<RuntimeFnBody> = if sandbox.is_unrestricted() {
        std::rc::Rc::new(f)
    } else {
        let sandbox = sandbox.clone();
        let fn_name = name.to_string();
        let path_indices: Vec<usize> = path_args.to_vec();
        std::rc::Rc::new(move |args: &[Value]| {
            sandbox.check(cap, &fn_name)?;
            for &idx in &path_indices {
                if let Some(val) = args.get(idx) {
                    if let Some(p) = val.as_str() {
                        sandbox.check_path(p, &fn_name)?;
                    }
                }
            }
            f(args)
        })
    };
    let for_func = checked.clone();
    let for_runtime = checked;
    let func_name = name.to_string();
    env.set(
        sema_core::intern(name),
        Value::native_fn(sema_core::NativeFn::simple_with_runtime(
            name,
            move |args| match for_func(args)? {
                NativeOutcome::Return(value) => Ok(value),
                _ => Err(sema_core::SemaError::eval(format!(
                    "{func_name}: native suspended outside the cooperative runtime"
                ))),
            },
            move |_ctx, args| for_runtime(args),
        )),
    );
}

/// Like [`register_runtime_fn_path_gated`], but the body also receives the
/// evaluator [`EvalContext`] on both ABIs (via
/// [`NativeFn::with_ctx_runtime`](sema_core::NativeFn::with_ctx_runtime)). Used
/// by resource registries (`kv/open`, `serial/open`, `db/open`,
/// `db/open-memory`) whose open op still offloads on the runtime path yet must
/// register an interpreter-teardown hook against the owning interpreter's
/// context (C6). The sandbox capability + path checks are applied identically to
/// [`register_runtime_fn_path_gated`].
#[cfg(not(target_arch = "wasm32"))]
fn register_runtime_fn_path_gated_ctx(
    env: &Env,
    sandbox: &Sandbox,
    cap: Caps,
    name: &str,
    path_args: &[usize],
    f: impl Fn(&sema_core::EvalContext, &[Value]) -> sema_core::runtime::NativeResult + 'static,
) {
    use sema_core::runtime::NativeOutcome;
    type RuntimeFnBodyCtx =
        dyn Fn(&sema_core::EvalContext, &[Value]) -> sema_core::runtime::NativeResult;
    let checked: std::rc::Rc<RuntimeFnBodyCtx> = if sandbox.is_unrestricted() {
        std::rc::Rc::new(f)
    } else {
        let sandbox = sandbox.clone();
        let fn_name = name.to_string();
        let path_indices: Vec<usize> = path_args.to_vec();
        std::rc::Rc::new(move |ctx: &sema_core::EvalContext, args: &[Value]| {
            sandbox.check(cap, &fn_name)?;
            for &idx in &path_indices {
                if let Some(val) = args.get(idx) {
                    if let Some(p) = val.as_str() {
                        sandbox.check_path(p, &fn_name)?;
                    }
                }
            }
            f(ctx, args)
        })
    };
    let for_func = checked.clone();
    let for_runtime = checked;
    let func_name = name.to_string();
    env.set(
        sema_core::intern(name),
        Value::native_fn(sema_core::NativeFn::with_ctx_runtime(
            name,
            move |ctx, args| match for_func(ctx, args)? {
                NativeOutcome::Return(value) => Ok(value),
                _ => Err(sema_core::SemaError::eval(format!(
                    "{func_name}: native suspended outside the cooperative runtime"
                ))),
            },
            move |call, args| for_runtime(call.eval_context, args),
        )),
    );
}

/// [`register_fn_path_gated`] for the common shape where argument 1 is the
/// only path.
#[cfg(not(target_arch = "wasm32"))]
fn register_fn_path_gated0(
    env: &Env,
    sandbox: &Sandbox,
    cap: Caps,
    name: &str,
    f: impl Fn(&[Value]) -> Result<Value, sema_core::SemaError> + 'static,
) {
    register_fn_path_gated(env, sandbox, cap, name, &[0], f);
}

/// [`register_runtime_fn_path_gated`] for the common shape where argument 1
/// is the only path.
#[cfg(not(target_arch = "wasm32"))]
fn register_runtime_fn_path_gated0(
    env: &Env,
    sandbox: &Sandbox,
    cap: Caps,
    name: &str,
    f: impl Fn(&[Value]) -> sema_core::runtime::NativeResult + 'static,
) {
    register_runtime_fn_path_gated(env, sandbox, cap, name, &[0], f);
}

/// Register a native that retains no argument beyond the call and runs no
/// callback. A native that stores an argument, or that calls one, declares the
/// position through [`register_fn_with_escaping_args`]; a cooperative
/// higher-order function uses `list::register_hof`.
fn register_fn(
    env: &Env,
    name: &str,
    f: impl Fn(&[Value]) -> Result<Value, sema_core::SemaError> + 'static,
) {
    register_fn_with_escaping_args(env, name, &[], f);
}

fn register_fn_with_escaping_args(
    env: &Env,
    name: &str,
    escaping_args: &'static [usize],
    f: impl Fn(&[Value]) -> Result<Value, sema_core::SemaError> + 'static,
) {
    env.set(
        sema_core::intern(name),
        Value::native_fn(sema_core::NativeFn::simple(name, f).with_escaping_args(escaping_args)),
    );
}

/// Like [`register_fn`], but the op body speaks the runtime native ABI
/// (`NativeResult`) so its `in_runtime_quantum` branch can return a
/// `NativeOutcome::Suspend` (an external-wait offload) directly. The single body
/// is exposed under both ABIs: the runtime callback returns its
/// `NativeOutcome`, while the synchronous value callback unwraps a plain
/// `Return` when no runtime quantum is active. Mirrors
/// [`register_runtime_fn_path_gated`] without the sandbox checks.
fn register_runtime_fn(
    env: &Env,
    name: &str,
    f: impl Fn(&[Value]) -> sema_core::runtime::NativeResult + 'static,
) {
    use sema_core::runtime::NativeOutcome;
    let body = std::rc::Rc::new(f);
    let for_func = body.clone();
    let for_runtime = body;
    let func_name = name.to_string();
    env.set(
        sema_core::intern(name),
        Value::native_fn(sema_core::NativeFn::simple_with_runtime(
            name,
            move |args| match for_func(args)? {
                NativeOutcome::Return(value) => Ok(value),
                _ => Err(sema_core::SemaError::eval(format!(
                    "{func_name}: native suspended outside the cooperative runtime"
                ))),
            },
            move |_ctx, args| for_runtime(args),
        )),
    );
}

/// Register a runtime-only native: the body speaks `NativeResult` and the
/// plain value ABI is an error, because the op needs an active runtime task
/// context (promise and channel operations). `escaping_args` marks argument
/// positions the runtime must snapshot before the call.
fn register_runtime_only_fn(
    env: &Env,
    name: &str,
    escaping_args: &'static [usize],
    f: impl Fn(&[Value]) -> sema_core::runtime::NativeResult + 'static,
) {
    env.set(
        sema_core::intern(name),
        Value::native_fn(
            sema_core::NativeFn::simple_result(name, f).with_escaping_args(escaping_args),
        ),
    );
}

/// Like [`register_runtime_fn`], but cap-gated (no path check) — for ops that
/// need a single capability check ahead of a runtime-ABI body (`zip/*`,
/// `tar/*`, `patch/apply-file`). The sandbox check is applied identically under
/// both ABIs before the body runs.
#[cfg(not(target_arch = "wasm32"))]
fn register_runtime_fn_gated(
    env: &Env,
    sandbox: &Sandbox,
    cap: Caps,
    name: &str,
    f: impl Fn(&[Value]) -> sema_core::runtime::NativeResult + 'static,
) {
    if sandbox.is_unrestricted() {
        register_runtime_fn(env, name, f);
    } else {
        let sandbox = sandbox.clone();
        let fn_name = name.to_string();
        register_runtime_fn(env, name, move |args| {
            sandbox.check(cap, &fn_name)?;
            f(args)
        });
    }
}
