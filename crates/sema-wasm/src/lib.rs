use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::{Rc, Weak};

use js_sys::Date;
use sema_core::{pretty_print, ArgsExt, Env, NativeFn, SemaError, Value, ValueView};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

// The Promise driver owns browser-turn scheduling, root-tagged output, and the
// runtime-ABI HTTP adapter used by Promise-based evaluation and debugging.
mod driver;
mod output;

thread_local! {
    /// Completed lines of output (flushed by println/newline)
    static OUTPUT: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Current line being built by display/print (not yet flushed)
    static LINE_BUF: RefCell<String> = const { RefCell::new(String::new()) };
    /// Start time for sys/elapsed (milliseconds since epoch)
    static WASM_START_MS: f64 = Date::now();
    /// In-memory virtual filesystem for WASM
    static VFS: RefCell<BTreeMap<String, String>> = const { RefCell::new(BTreeMap::new()) };
    /// Virtual directories (tracked for file/mkdir, file/is-directory?)
    static VFS_DIRS: RefCell<BTreeSet<String>> = RefCell::new({
        let mut s = BTreeSet::new();
        s.insert("/".to_string());
        s
    });
    /// Optional sink called with each completed output line as it is produced
    /// (installed via `setOutputSink`). The Web Worker uses it to stream
    /// `println` output to the main thread live, so a long-running program
    /// (e.g. one that really sleeps) shows output as it happens instead of all
    /// at once at the end. `None` on the main thread (output is batched).
    static OUTPUT_SINK: RefCell<Option<js_sys::Function>> = const { RefCell::new(None) };
}

/// Active debug session state for cooperative execution on the unified runtime.
/// The program's VM is owned by the runtime (submitted as `handle`'s root); the
/// session keeps only the headless `DebugState` (registered via an
/// `ActiveDebugGuard` around each drive so `run_parked_quantum` runs the
/// debug-aware quantum) and the root handle it polls for settlement.
struct DebugSession {
    owner: Weak<sema_eval::Interpreter>,
    debug: sema_vm::DebugState,
    handle: sema_vm::runtime::RootHandle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OwnerRelation {
    Same,
    Foreign,
    Dead,
}

fn weak_owner_relation<T>(owner: &Weak<T>, current: &Rc<T>) -> OwnerRelation {
    match owner.upgrade() {
        Some(owner) if Rc::ptr_eq(&owner, current) => OwnerRelation::Same,
        Some(_) => OwnerRelation::Foreign,
        None => OwnerRelation::Dead,
    }
}

impl DebugSession {
    fn is_owned_by(&self, interp: &Rc<sema_eval::Interpreter>) -> bool {
        weak_owner_relation(&self.owner, interp) == OwnerRelation::Same
    }
}

/// Thread-local legacy debugger ownership without a borrow spanning user code.
/// `Starting` closes admission before macro expansion; `Driving` retains root
/// identity/cancellation while `DebugSession` lives on `debug_drive`'s stack.
enum LegacyDebugSlot {
    Starting {
        owner: Weak<sema_eval::Interpreter>,
        stop_requested: bool,
    },
    Active(Box<DebugSession>),
    Driving {
        owner: Weak<sema_eval::Interpreter>,
        handle: sema_vm::runtime::RootHandle,
        stop_requested: bool,
    },
}

impl LegacyDebugSlot {
    fn owner(&self) -> &Weak<sema_eval::Interpreter> {
        match self {
            Self::Starting { owner, .. } | Self::Driving { owner, .. } => owner,
            Self::Active(session) => &session.owner,
        }
    }

    fn is_owned_by(&self, interp: &Rc<sema_eval::Interpreter>) -> bool {
        weak_owner_relation(self.owner(), interp) == OwnerRelation::Same
    }

    fn cancel_without_drive(self) {
        match self {
            Self::Active(session) => {
                let _ = session
                    .handle
                    .cancel(sema_core::runtime::CancelReason::HostStop);
            }
            Self::Driving { handle, .. } => {
                let _ = handle.cancel(sema_core::runtime::CancelReason::HostStop);
            }
            Self::Starting { .. } => {}
        }
    }
}

fn cancel_debug_root(runtime: &sema_vm::runtime::Runtime, handle: &sema_vm::runtime::RootHandle) {
    handle.cancel(sema_core::runtime::CancelReason::HostStop);
    let budget = sema_vm::runtime::DriveBudget::host_default();
    for _ in 0..10_000 {
        if !matches!(handle.poll_result(), sema_vm::runtime::RootPoll::Pending) {
            break;
        }
        if !matches!(
            runtime.drive(&budget),
            Ok(sema_vm::runtime::DriveState::Progress { .. })
        ) {
            break;
        }
    }
}

thread_local! {
    static DEBUG_SESSION: RefCell<Option<LegacyDebugSlot>> = const { RefCell::new(None) };
}

fn legacy_debug_owner_for(interp: &Rc<sema_eval::Interpreter>) -> Option<OwnerRelation> {
    DEBUG_SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let relation = weak_owner_relation(slot.as_ref()?.owner(), interp);
        if relation == OwnerRelation::Dead {
            let stale = slot.take().expect("legacy debug session disappeared");
            stale.cancel_without_drive();
            None
        } else {
            Some(relation)
        }
    })
}

fn legacy_debug_active_for(interp: &Rc<sema_eval::Interpreter>) -> bool {
    legacy_debug_owner_for(interp) == Some(OwnerRelation::Same)
}

struct LegacyStartReservation {
    owner: Weak<sema_eval::Interpreter>,
    armed: bool,
}

impl LegacyStartReservation {
    fn ensure_pending(&self) -> Result<(), &'static str> {
        DEBUG_SESSION.with(|slot| {
            let slot = slot.borrow();
            match slot.as_ref() {
                Some(LegacyDebugSlot::Starting {
                    owner,
                    stop_requested: false,
                }) if Weak::ptr_eq(owner, &self.owner) => Ok(()),
                Some(LegacyDebugSlot::Starting {
                    owner,
                    stop_requested: true,
                }) if Weak::ptr_eq(owner, &self.owner) => {
                    Err("synchronous debug start was stopped by a reentrant callback")
                }
                _ => Err("synchronous debug start lost its ownership reservation"),
            }
        })
    }

    fn activate(&mut self, session: Box<DebugSession>) -> Result<(), Box<DebugSession>> {
        let activated = DEBUG_SESSION.with(|slot| {
            let mut slot = slot.borrow_mut();
            let ready = matches!(
                slot.as_ref(),
                Some(LegacyDebugSlot::Starting {
                    owner,
                    stop_requested: false,
                }) if Weak::ptr_eq(owner, &self.owner)
            );
            if ready {
                *slot = Some(LegacyDebugSlot::Active(session));
                Ok(())
            } else {
                Err(session)
            }
        });
        if activated.is_ok() {
            self.armed = false;
        }
        activated
    }
}

impl Drop for LegacyStartReservation {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        DEBUG_SESSION.with(|slot| {
            let Ok(mut slot) = slot.try_borrow_mut() else {
                return;
            };
            let owned_start = matches!(
                slot.as_ref(),
                Some(LegacyDebugSlot::Starting { owner, .. })
                    if Weak::ptr_eq(owner, &self.owner)
            );
            if owned_start {
                slot.take();
            }
        });
    }
}

fn reserve_legacy_debug_start(
    interp: &Rc<sema_eval::Interpreter>,
) -> Result<(LegacyStartReservation, Option<Box<DebugSession>>), &'static str> {
    DEBUG_SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(existing) = slot.as_ref() {
            match weak_owner_relation(existing.owner(), interp) {
                OwnerRelation::Foreign => {
                    return Err("another interpreter has an active synchronous debug session");
                }
                OwnerRelation::Same => match existing {
                    LegacyDebugSlot::Active(_) => {}
                    LegacyDebugSlot::Starting { .. } | LegacyDebugSlot::Driving { .. } => {
                        return Err(
                            "a synchronous debug start or drive is already active on this interpreter",
                        );
                    }
                },
                OwnerRelation::Dead => {
                    slot.take()
                        .expect("legacy debug session disappeared")
                        .cancel_without_drive();
                }
            }
        }

        let replaced = match slot.take() {
            Some(LegacyDebugSlot::Active(session)) => Some(session),
            None => None,
            Some(other) => {
                *slot = Some(other);
                return Err("synchronous debug start could not reserve its session");
            }
        };
        let owner = Rc::downgrade(interp);
        *slot = Some(LegacyDebugSlot::Starting {
            owner: owner.clone(),
            stop_requested: false,
        });
        Ok((
            LegacyStartReservation { owner, armed: true },
            replaced,
        ))
    })
}

enum LegacyStopAction {
    Cancel(Box<DebugSession>),
    Requested,
    None,
}

fn request_legacy_debug_stop(interp: &Rc<sema_eval::Interpreter>) -> LegacyStopAction {
    DEBUG_SESSION.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return LegacyStopAction::None;
        };
        let Some(session) = slot.as_mut() else {
            return LegacyStopAction::None;
        };
        if !session.is_owned_by(interp) {
            return LegacyStopAction::None;
        }
        match session {
            LegacyDebugSlot::Starting { stop_requested, .. } => {
                *stop_requested = true;
                LegacyStopAction::Requested
            }
            LegacyDebugSlot::Driving { stop_requested, .. } => {
                *stop_requested = true;
                // Return control before the next source expression can run.
                let _ = sema_vm::with_active_debug(|debug| {
                    debug.pause_requested = true;
                    debug.instructions_remaining = debug.instructions_remaining.clamp(1, 128);
                });
                LegacyStopAction::Requested
            }
            LegacyDebugSlot::Active(_) => match slot.take() {
                Some(LegacyDebugSlot::Active(session)) => LegacyStopAction::Cancel(session),
                _ => unreachable!("active legacy debug session changed under one borrow"),
            },
        }
    })
}

fn take_legacy_debug_session_for_drive(
    interp: &Rc<sema_eval::Interpreter>,
) -> Option<Box<DebugSession>> {
    DEBUG_SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let active = matches!(
            slot.as_ref(),
            Some(LegacyDebugSlot::Active(session)) if session.is_owned_by(interp)
        );
        if !active {
            return None;
        }
        let Some(LegacyDebugSlot::Active(session)) = slot.take() else {
            unreachable!("checked active legacy debug session");
        };
        *slot = Some(LegacyDebugSlot::Driving {
            owner: session.owner.clone(),
            handle: session.handle.clone(),
            stop_requested: false,
        });
        Some(session)
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LegacyDriveReservation {
    Continue,
    Stop,
    Lost,
}

fn legacy_drive_reservation(
    interp: &Rc<sema_eval::Interpreter>,
    root: sema_core::runtime::RootId,
) -> LegacyDriveReservation {
    DEBUG_SESSION.with(|slot| {
        let slot = slot.borrow();
        match slot.as_ref() {
            Some(LegacyDebugSlot::Driving {
                owner,
                handle,
                stop_requested,
            }) if handle.id() == root
                && weak_owner_relation(owner, interp) == OwnerRelation::Same =>
            {
                if *stop_requested {
                    LegacyDriveReservation::Stop
                } else {
                    LegacyDriveReservation::Continue
                }
            }
            _ => LegacyDriveReservation::Lost,
        }
    })
}

fn restore_legacy_debug_session_after_drive(
    interp: &Rc<sema_eval::Interpreter>,
    session: Box<DebugSession>,
) -> Result<(), Box<DebugSession>> {
    let root = session.handle.id();
    DEBUG_SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let restorable = matches!(
            slot.as_ref(),
            Some(LegacyDebugSlot::Driving {
                owner,
                handle,
                stop_requested: false,
            }) if handle.id() == root
                && weak_owner_relation(owner, interp) == OwnerRelation::Same
        );
        if restorable {
            *slot = Some(LegacyDebugSlot::Active(session));
            Ok(())
        } else {
            Err(session)
        }
    })
}

fn clear_legacy_drive_reservation(
    interp: &Rc<sema_eval::Interpreter>,
    root: sema_core::runtime::RootId,
) {
    DEBUG_SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let owned = matches!(
            slot.as_ref(),
            Some(LegacyDebugSlot::Driving {
                owner,
                handle,
                ..
            }) if handle.id() == root
                && weak_owner_relation(owner, interp) == OwnerRelation::Same
        );
        if owned {
            slot.take();
        }
    });
}

const VFS_MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024; // 16 MB total
const VFS_MAX_FILE_BYTES: usize = 1024 * 1024; // 1 MB per file
const VFS_MAX_FILES: usize = 256;

/// Total bytes currently stored in the VFS, computed on demand instead of
/// hand-maintained at every mutation site (at most `VFS_MAX_FILES` short
/// strings, so an O(n) scan is not measurable — this is called once per
/// write/append quota check and by the rare, JS-driven `vfsStats` query).
fn vfs_total_bytes() -> usize {
    VFS.with(|vfs| vfs.borrow().values().map(|s| s.len()).sum())
}

fn vfs_check_quota(file_name: &str, new_content_len: usize) -> Result<(), SemaError> {
    if new_content_len > VFS_MAX_FILE_BYTES {
        return Err(SemaError::eval(format!(
            "VFS quota exceeded: file '{}' is {} bytes, max {} bytes per file",
            file_name, new_content_len, VFS_MAX_FILE_BYTES
        )));
    }

    VFS.with(|vfs| {
        let map = vfs.borrow();
        let old_len = map.get(file_name).map_or(0, |s| s.len());
        let is_new_file = !map.contains_key(file_name);

        if is_new_file && map.len() >= VFS_MAX_FILES {
            return Err(SemaError::eval(format!(
                "VFS quota exceeded: max {} files",
                VFS_MAX_FILES
            )));
        }

        let total = vfs_total_bytes();
        let new_total = total
            .saturating_add(new_content_len)
            .saturating_sub(old_len);
        if new_total > VFS_MAX_TOTAL_BYTES {
            return Err(SemaError::eval(format!(
                "VFS quota exceeded: would use {} bytes, max {} bytes total",
                new_total, VFS_MAX_TOTAL_BYTES
            )));
        }

        Ok(())
    })
}

/// Normalize a VFS path to canonical form: always starts with "/",
/// no trailing slash (except root), collapsed "//", resolved "." segments,
/// ".." rejected (no parent traversal in sandbox).
fn normalize_path(path: &str) -> Result<String, SemaError> {
    let path = path.trim();
    if path.is_empty() || path == "/" {
        return Ok("/".to_string());
    }

    let mut segments: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                return Err(SemaError::eval(
                    "VFS path error: '..' parent traversal not allowed",
                ));
            }
            s => segments.push(s),
        }
    }

    if segments.is_empty() {
        return Ok("/".to_string());
    }

    let mut result = String::with_capacity(path.len() + 1);
    for seg in &segments {
        result.push('/');
        result.push_str(seg);
    }
    Ok(result)
}

/// Record a directory and all of its ancestors. File writes use this so a
/// nested file remains discoverable through `file/list`, VFS persistence, and
/// the browser file tree without requiring a separate `file/mkdir` call.
fn vfs_register_directory(path: &str) {
    VFS_DIRS.with(|dirs| {
        let mut dirs = dirs.borrow_mut();
        let mut current = String::new();
        for segment in path.trim_matches('/').split('/').filter(|s| !s.is_empty()) {
            current.push('/');
            current.push_str(segment);
            dirs.insert(current.clone());
        }
    });
}

fn vfs_register_parent_dirs(path: &str) {
    if let Some((parent, _)) = path.rsplit_once('/') {
        if !parent.is_empty() {
            vfs_register_directory(parent);
        }
    }
}

/// Append text to the current line buffer (no newline).
///
/// Also forwards `s` through `sema_core::write_stdout`. The fallback hook is a
/// no-op; a root submitted with `RootOptions::capture_output` routes it to the
/// Promise driver's root-tagged sink instead.
///
/// A promise-driven root's own output therefore has no business in
/// `LINE_BUF`/`OUTPUT` at all: nothing ever drains those for it,
/// so appending there would grow unboundedly for a long-running/looping
/// promise-driven program. Skip compatibility accumulation while a promise-
/// driven turn is active; `write_stdout` below is this root's only real sink.
fn append_output(s: &str) {
    if !driver::promise_driven_root_active() {
        LINE_BUF.with(|b| b.borrow_mut().push_str(s));
    }
    sema_core::write_stdout(s);
}

/// Error-channel counterpart to [`append_output`]. Synchronous entry points
/// retain their single buffered `output` array, while a capturing runtime root emits
/// a real stderr-tagged `OutputEvent` for Promise/debugger consumers.
fn append_error_output(s: &str) {
    if !driver::promise_driven_root_active() {
        LINE_BUF.with(|b| b.borrow_mut().push_str(s));
    }
    sema_core::write_stderr(s);
}

/// End the current line.
///
/// During a promise-driven turn the newline goes to the root's own sink, so
/// consumers can tell `println` from `display`. `LINE_BUF` and `OUTPUT` belong
/// to the synchronous channel and are not touched: nothing drains them for such
/// a root, so a long-running program would grow them without bound.
fn flush_line() {
    end_line(sema_core::write_stdout);
}

/// Error-channel counterpart to [`flush_line`]: the newline follows the text it
/// ends onto stderr.
fn flush_error_line() {
    end_line(sema_core::write_stderr);
}

fn end_line(write: fn(&str)) {
    if driver::promise_driven_root_active() {
        write("\n");
        return;
    }
    let line = LINE_BUF.with(|b| {
        let line = b.borrow().clone();
        b.borrow_mut().clear();
        line
    });
    OUTPUT.with(|o| o.borrow_mut().push(line.clone()));
    // Stream the line live if a sink is installed (Web Worker path).
    OUTPUT_SINK.with(|s| {
        if let Some(f) = s.borrow().as_ref() {
            let _ = f.call1(&JsValue::NULL, &JsValue::from_str(&line));
        }
    });
}

/// Take all completed output lines, flushing any partial line first.
fn take_output() -> Vec<String> {
    // Flush any trailing partial line
    LINE_BUF.with(|b| {
        let buf = b.borrow();
        if !buf.is_empty() {
            let line = buf.clone();
            drop(buf);
            b.borrow_mut().clear();
            OUTPUT.with(|o| o.borrow_mut().push(line));
        }
    });
    OUTPUT.with(|o| o.borrow_mut().drain(..).collect())
}

/// Instruction budget per cooperative VM yield. The VM will execute up to this
/// many instructions before yielding back to the browser event loop.
const WASM_DEBUG_INSTRUCTION_BUDGET: u32 = 500_000;

fn synchronous_http_error(name: &str) -> SemaError {
    SemaError::eval(format!(
        "{name}: synchronous WebAssembly evaluation cannot perform HTTP requests; use evalPromise"
    ))
}

fn js_err(error: &JsValue) -> String {
    error
        .as_string()
        .or_else(|| {
            js_sys::Reflect::get(error, &JsValue::from_str("message"))
                .ok()
                .and_then(|message| message.as_string())
        })
        .unwrap_or_else(|| "error".to_string())
}

/// Register print/println/display/newline that write to the output buffer instead of stdout
type WasmNativeFn = Box<dyn Fn(&[Value]) -> Result<Value, SemaError>>;

/// Make `sema_core::write_stdout`/`write_stderr`'s NON-capturing fallback
/// (`HOST_STDOUT_HOOK`/`HOST_STDERR_HOOK`) an inert no-op, so `append_output`'s
/// new `write_stdout` forward has zero effect outside a capturing runtime root.
/// Without this, the fallback is `print!`/`eprint!` — real syscalls
/// that are `unsupported` on wasm32-unknown-unknown and `.expect()`-panic
/// there (the same class of bug this session already found and fixed for
/// `Instant::now()`/`std::thread::spawn`). Idempotent; called once per
/// `WasmInterpreter` construction via `register_wasm_io`. HOST-ADAPTER-ONLY: the
/// wasm host owns the process, so installing the core fallback hooks is
/// sanctioned (see `sema_core::set_host_stdout_hook`).
fn install_noop_core_output_hooks() {
    sema_core::set_host_stdout_hook(Some(Box::new(|_s: &str| {})));
    sema_core::set_host_stderr_hook(Some(Box::new(|_s: &str| {})));
}

/// Space-join the arguments of a print-style builtin. With `raw_strings`,
/// string arguments print without quotes (`display`/`println`); otherwise
/// every argument uses its `Display` form.
fn join_args(args: &[Value], raw_strings: bool) -> String {
    args.iter()
        .map(|arg| match arg.as_str() {
            Some(s) if raw_strings => s.to_string(),
            _ => format!("{arg}"),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn register_wasm_io(env: &Env) {
    install_noop_core_output_hooks();
    let register = |name: &str, f: WasmNativeFn| {
        env.set(
            sema_core::intern(name),
            Value::native_fn(NativeFn::simple(name, move |args| f(args))),
        );
    };

    // HTTP is structurally suspending in a Promise-driven quantum. The value
    // ABI remains present for synchronous JS entry points, but it rejects with
    // an actionable boundary error instead of blocking or replaying the root.
    let register_http = |name: &str, method: &'static str, f: WasmNativeFn| {
        let f: driver::SyncHttpFn = Rc::from(f);
        let synchronous = Rc::clone(&f);
        env.set(
            sema_core::intern(name),
            Value::native_fn(NativeFn::simple_with_runtime(
                name,
                move |args| (f)(args),
                driver::runtime_http_fn(method, synchronous),
            )),
        );
    };

    // display: append to current line, no newline (like native print! without newline)
    register(
        "display",
        Box::new(|args: &[Value]| {
            append_output(&join_args(args, true));
            Ok(Value::nil())
        }),
    );

    // print: append to current line, no newline
    register(
        "print",
        Box::new(|args: &[Value]| {
            append_output(&join_args(args, false));
            Ok(Value::nil())
        }),
    );

    // println: append to current line, then flush (emit newline)
    register(
        "println",
        Box::new(|args: &[Value]| {
            append_output(&join_args(args, true));
            flush_line();
            Ok(Value::nil())
        }),
    );

    // pprint: pretty-print a value and flush
    register(
        "pprint",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("pprint", "1", args.len()));
            }
            append_output(&pretty_print(&args[0], 80));
            flush_line();
            Ok(Value::nil())
        }),
    );

    // newline: flush current line
    register(
        "newline",
        Box::new(|_args: &[Value]| {
            flush_line();
            Ok(Value::nil())
        }),
    );

    register(
        "print-error",
        Box::new(|args: &[Value]| {
            append_error_output(&format!("[error] {}", join_args(args, false)));
            flush_error_line();
            Ok(Value::nil())
        }),
    );

    register(
        "println-error",
        Box::new(|args: &[Value]| {
            append_error_output(&format!("[error] {}", join_args(args, false)));
            flush_error_line();
            Ok(Value::nil())
        }),
    );

    // time-ms: use Date.now() from the web platform
    register(
        "time-ms",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("time-ms", "0", args.len()));
            }
            Ok(Value::int(Date::now() as i64))
        }),
    );

    // term/* pass-through shims (ANSI codes are useless in the browser)
    for name in &[
        "term/bold",
        "term/dim",
        "term/italic",
        "term/underline",
        "term/inverse",
        "term/strikethrough",
        "term/black",
        "term/red",
        "term/green",
        "term/yellow",
        "term/blue",
        "term/magenta",
        "term/cyan",
        "term/white",
        "term/gray",
        "term/strip",
    ] {
        let fn_name = name.to_string();
        register(
            name,
            Box::new(move |args: &[Value]| {
                if args.len() != 1 {
                    return Err(SemaError::arity(&fn_name, "1", args.len()));
                }
                let text = args.str_at(0, &fn_name)?;
                Ok(Value::string(text))
            }),
        );
    }

    // term/style: return first arg unchanged
    register(
        "term/style",
        Box::new(|args: &[Value]| {
            if args.is_empty() {
                return Err(SemaError::arity("term/style", "1+", args.len()));
            }
            let text = args.str_at(0, "term/style")?;
            Ok(Value::string(text))
        }),
    );

    // term/rgb: return first arg unchanged
    register(
        "term/rgb",
        Box::new(|args: &[Value]| {
            if args.len() != 4 {
                return Err(SemaError::arity("term/rgb", "4", args.len()));
            }
            let text = args.str_at(0, "term/rgb")?;
            Ok(Value::string(text))
        }),
    );

    // sys/platform
    register(
        "sys/platform",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/platform", "0", args.len()));
            }
            Ok(Value::string("web"))
        }),
    );

    // sys/arch
    register(
        "sys/arch",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/arch", "0", args.len()));
            }
            Ok(Value::string("wasm32"))
        }),
    );

    // sys/os
    register(
        "sys/os",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/os", "0", args.len()));
            }
            Ok(Value::string("web"))
        }),
    );

    // sys/elapsed: nanoseconds since WASM module load
    register(
        "sys/elapsed",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/elapsed", "0", args.len()));
            }
            let nanos = WASM_START_MS.with(|&start| ((Date::now() - start) * 1_000_000.0) as i64);
            Ok(Value::int(nanos))
        }),
    );

    // sleep: no-op in WASM
    register(
        "sleep",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("sleep", "1", args.len()));
            }
            args.int_at(0, "sleep")?;
            Ok(Value::nil())
        }),
    );

    // env: always nil in WASM
    register(
        "env",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("env", "1", args.len()));
            }
            args.str_at(0, "env")?;
            Ok(Value::nil())
        }),
    );

    // sys/set-env: no-op in WASM
    register(
        "sys/set-env",
        Box::new(|args: &[Value]| {
            if args.len() != 2 {
                return Err(SemaError::arity("sys/set-env", "2", args.len()));
            }
            args.str_at(0, "sys/set-env")?;
            args.str_at(1, "sys/set-env")?;
            Ok(Value::nil())
        }),
    );

    // sys/env-all: empty map in WASM
    register(
        "sys/env-all",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/env-all", "0", args.len()));
            }
            Ok(Value::map(std::collections::BTreeMap::new()))
        }),
    );

    // exit: not supported in WASM
    register(
        "exit",
        Box::new(|_args: &[Value]| Err(SemaError::eval("exit not supported in WASM"))),
    );

    // sys/interactive?: always false in WASM
    register(
        "sys/interactive?",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/interactive?", "0", args.len()));
            }
            Ok(Value::bool(false))
        }),
    );

    // path/join: join path segments with "/"
    register(
        "path/join",
        Box::new(|args: &[Value]| {
            if args.is_empty() {
                return Err(SemaError::arity("path/join", "1+", 0));
            }
            let parts = (0..args.len())
                .map(|i| args.str_at(i, "path/join"))
                .collect::<Result<Vec<_>, _>>()?;
            let joined = parts
                .iter()
                .enumerate()
                .fold(String::new(), |mut acc, (i, part)| {
                    if i > 0 && !acc.ends_with('/') && !part.starts_with('/') {
                        acc.push('/');
                    }
                    acc.push_str(part);
                    acc
                });
            Ok(Value::string(&joined))
        }),
    );

    // path/dir (canonical) + path/dirname (legacy alias): parent directory of a path.
    // Returns "" when there is no parent component.
    fn wasm_path_dir(args: &[Value]) -> Result<Value, SemaError> {
        if args.len() != 1 {
            return Err(SemaError::arity("path/dir", "1", args.len()));
        }
        let s = args.str_at(0, "path/dir")?;
        let trimmed = s.trim_end_matches('/');
        match trimmed.rfind('/') {
            Some(0) => Ok(Value::string("/")),
            Some(pos) => Ok(Value::string(&trimmed[..pos])),
            None => Ok(Value::string("")),
        }
    }
    register("path/dir", Box::new(wasm_path_dir));
    register("path/dirname", Box::new(wasm_path_dir));

    // path/filename (canonical) + path/basename (legacy alias): filename component of a path.
    fn wasm_path_filename(args: &[Value]) -> Result<Value, SemaError> {
        if args.len() != 1 {
            return Err(SemaError::arity("path/filename", "1", args.len()));
        }
        let s = args.str_at(0, "path/filename")?;
        let trimmed = s.trim_end_matches('/');
        match trimmed.rfind('/') {
            Some(pos) => Ok(Value::string(&trimmed[pos + 1..])),
            None => Ok(Value::string(trimmed)),
        }
    }
    register("path/filename", Box::new(wasm_path_filename));
    register("path/basename", Box::new(wasm_path_filename));

    // path/extension (canonical) + path/ext (legacy alias): file extension (without dot).
    // Returns "" when the path has no extension.
    fn wasm_path_extension(args: &[Value]) -> Result<Value, SemaError> {
        if args.len() != 1 {
            return Err(SemaError::arity("path/extension", "1", args.len()));
        }
        let s = args.str_at(0, "path/extension")?;
        let trimmed = s.trim_end_matches('/');
        let basename = match trimmed.rfind('/') {
            Some(pos) => &trimmed[pos + 1..],
            None => trimmed,
        };
        match basename.rfind('.') {
            Some(0) | None => Ok(Value::string("")),
            Some(pos) => Ok(Value::string(&basename[pos + 1..])),
        }
    }
    register("path/extension", Box::new(wasm_path_extension));
    register("path/ext", Box::new(wasm_path_extension));

    // path/absolute: in WASM, just return the input unchanged
    register(
        "path/absolute",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("path/absolute", "1", args.len()));
            }
            let s = args.str_at(0, "path/absolute")?;
            Ok(Value::string(s))
        }),
    );

    // --- web/* namespace: browser environment detection (WASM-only) ---

    register(
        "web/user-agent",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("web/user-agent", "0", args.len()));
            }
            match js_sys::eval("navigator.userAgent") {
                Ok(val) => match val.as_string() {
                    Some(s) => Ok(Value::string(&s)),
                    None => Ok(Value::nil()),
                },
                Err(_) => Ok(Value::nil()),
            }
        }),
    );

    register(
        "web/user-agent-data",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("web/user-agent-data", "0", args.len()));
            }
            // navigator.userAgentData is Chromium-only; returns nil on Firefox/Safari
            let script = r#"
                (function() {
                    var d = navigator.userAgentData;
                    if (!d) return null;
                    return JSON.stringify({
                        mobile: d.mobile,
                        platform: d.platform,
                        brands: d.brands.map(function(b) { return b.brand + "/" + b.version; })
                    });
                })()
            "#;
            match js_sys::eval(script) {
                Ok(val) => match val.as_string() {
                    Some(json_str) => {
                        // Parse the JSON into a Sema map
                        match serde_json::from_str::<serde_json::Value>(&json_str) {
                            Ok(json) => Ok(sema_core::json_to_value(&json)),
                            Err(_) => Ok(Value::nil()),
                        }
                    }
                    None => Ok(Value::nil()),
                },
                Err(_) => Ok(Value::nil()),
            }
        }),
    );

    // --- HTTP via Promise-driven runtime suspension ---

    register_http(
        "http/get",
        "GET",
        Box::new(|args: &[Value]| {
            if args.is_empty() || args.len() > 2 {
                return Err(SemaError::arity("http/get", "1 or 2", args.len()));
            }
            let url = args.str_at(0, "http/get")?;
            let _ = url;
            Err(synchronous_http_error("http/get"))
        }),
    );

    register_http(
        "http/post",
        "POST",
        Box::new(|args: &[Value]| {
            if args.len() < 2 || args.len() > 3 {
                return Err(SemaError::arity("http/post", "2 or 3", args.len()));
            }
            let url = args.str_at(0, "http/post")?;
            let _ = url;
            Err(synchronous_http_error("http/post"))
        }),
    );

    register_http(
        "http/put",
        "PUT",
        Box::new(|args: &[Value]| {
            if args.len() < 2 || args.len() > 3 {
                return Err(SemaError::arity("http/put", "2 or 3", args.len()));
            }
            let url = args.str_at(0, "http/put")?;
            let _ = url;
            Err(synchronous_http_error("http/put"))
        }),
    );

    register_http(
        "http/delete",
        "DELETE",
        Box::new(|args: &[Value]| {
            if args.is_empty() || args.len() > 2 {
                return Err(SemaError::arity("http/delete", "1 or 2", args.len()));
            }
            let url = args.str_at(0, "http/delete")?;
            let _ = url;
            Err(synchronous_http_error("http/delete"))
        }),
    );

    register_http(
        "http/request",
        "REQUEST",
        Box::new(|args: &[Value]| {
            if args.len() < 2 || args.len() > 4 {
                return Err(SemaError::arity("http/request", "2-4", args.len()));
            }
            let method = args.str_at(0, "http/request")?;
            let url = args.str_at(1, "http/request")?;
            let _ = (method, url);
            Err(synchronous_http_error("http/request"))
        }),
    );

    // --- sys/* stubs for unsupported system functions ---

    register(
        "sys/args",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/args", "0", args.len()));
            }
            Ok(Value::list(Vec::new()))
        }),
    );

    register(
        "sys/cwd",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/cwd", "0", args.len()));
            }
            Ok(Value::string("/"))
        }),
    );

    register(
        "sys/home-dir",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/home-dir", "0", args.len()));
            }
            Ok(Value::nil())
        }),
    );

    register(
        "sys/temp-dir",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/temp-dir", "0", args.len()));
            }
            Ok(Value::string("/tmp"))
        }),
    );

    register(
        "sys/hostname",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/hostname", "0", args.len()));
            }
            Ok(Value::nil())
        }),
    );

    register(
        "sys/user",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/user", "0", args.len()));
            }
            Ok(Value::nil())
        }),
    );

    register(
        "sys/pid",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/pid", "0", args.len()));
            }
            Ok(Value::int(0))
        }),
    );

    register(
        "sys/which",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("sys/which", "1", args.len()));
            }
            args.str_at(0, "sys/which")?;
            Ok(Value::nil())
        }),
    );

    register(
        "sys/tty",
        Box::new(|args: &[Value]| {
            if !args.is_empty() {
                return Err(SemaError::arity("sys/tty", "0", args.len()));
            }
            Ok(Value::nil())
        }),
    );

    // --- VFS file operation shims ---

    register(
        "file/read",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("file/read", "1", args.len()));
            }
            let path = args.str_at(0, "file/read")?;
            let path = &normalize_path(path)?;
            VFS.with(|vfs| match vfs.borrow().get(path.as_str()) {
                Some(content) => Ok(Value::string(content)),
                None => Err(SemaError::Io(format!("file/read {path}: No such file"))),
            })
        }),
    );

    register(
        "file/write",
        Box::new(|args: &[Value]| {
            if args.len() != 2 {
                return Err(SemaError::arity("file/write", "2", args.len()));
            }
            let path = args.str_at(0, "file/write")?;
            let path = &normalize_path(path)?;
            let content = args.str_at(1, "file/write")?;
            vfs_check_quota(path, content.len())?;
            VFS.with(|vfs| {
                vfs.borrow_mut()
                    .insert(path.to_string(), content.to_string());
            });
            vfs_register_parent_dirs(path);
            Ok(Value::nil())
        }),
    );

    register(
        "file/exists?",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("file/exists?", "1", args.len()));
            }
            let path = args.str_at(0, "file/exists?")?;
            let path = &normalize_path(path)?;
            let in_vfs = VFS.with(|vfs| vfs.borrow().contains_key(path.as_str()));
            let in_dirs = VFS_DIRS.with(|dirs| dirs.borrow().contains(path.as_str()));
            Ok(Value::bool(in_vfs || in_dirs))
        }),
    );

    register(
        "file/delete",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("file/delete", "1", args.len()));
            }
            let path = args.str_at(0, "file/delete")?;
            let path = &normalize_path(path)?;
            VFS.with(|vfs| match vfs.borrow_mut().remove(path.as_str()) {
                Some(_) => Ok(Value::nil()),
                None => Err(SemaError::Io(format!("file/delete {path}: No such file"))),
            })
        }),
    );

    register(
        "file/rename",
        Box::new(|args: &[Value]| {
            if args.len() != 2 {
                return Err(SemaError::arity("file/rename", "2", args.len()));
            }
            let from = args.str_at(0, "file/rename")?;
            let from = &normalize_path(from)?;
            let to = args.str_at(1, "file/rename")?;
            let to = &normalize_path(to)?;
            VFS.with(|vfs| {
                let mut map = vfs.borrow_mut();
                match map.remove(from.as_str()) {
                    Some(content) => {
                        map.insert(to.to_string(), content);
                        drop(map);
                        vfs_register_parent_dirs(to);
                        Ok(Value::nil())
                    }
                    None => Err(SemaError::Io(format!(
                        "file/rename {from} -> {to}: No such file"
                    ))),
                }
            })
        }),
    );

    register(
        "file/list",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("file/list", "1", args.len()));
            }
            let dir = args.str_at(0, "file/list")?;
            let dir = &normalize_path(dir)?;
            let prefix = if dir == "/" {
                "/".to_string()
            } else {
                format!("{dir}/")
            };
            let mut names = BTreeSet::new();
            VFS.with(|vfs| {
                for key in vfs.borrow().keys() {
                    if let Some(rest) = key.strip_prefix(&prefix) {
                        if !rest.is_empty() && !rest.contains('/') {
                            names.insert(rest.to_string());
                        }
                    }
                }
            });
            VFS_DIRS.with(|dirs| {
                for d in dirs.borrow().iter() {
                    if let Some(rest) = d.strip_prefix(&prefix) {
                        if !rest.is_empty() && !rest.contains('/') {
                            names.insert(rest.to_string());
                        }
                    }
                }
            });
            let entries: Vec<Value> = names.into_iter().map(|n| Value::string(&n)).collect();
            Ok(Value::list(entries))
        }),
    );

    register(
        "file/mkdir",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("file/mkdir", "1", args.len()));
            }
            let path = args.str_at(0, "file/mkdir")?;
            let path = &normalize_path(path)?;
            vfs_register_directory(path);
            Ok(Value::nil())
        }),
    );

    register(
        "file/is-directory?",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("file/is-directory?", "1", args.len()));
            }
            let path = args.str_at(0, "file/is-directory?")?;
            let path = &normalize_path(path)?;
            Ok(Value::bool(
                VFS_DIRS.with(|dirs| dirs.borrow().contains(path.as_str())),
            ))
        }),
    );

    register(
        "file/is-file?",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("file/is-file?", "1", args.len()));
            }
            let path = args.str_at(0, "file/is-file?")?;
            let path = &normalize_path(path)?;
            Ok(Value::bool(
                VFS.with(|vfs| vfs.borrow().contains_key(path.as_str())),
            ))
        }),
    );

    register(
        "file/is-symlink?",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("file/is-symlink?", "1", args.len()));
            }
            let _path = args.str_at(0, "file/is-symlink?")?;
            Ok(Value::bool(false))
        }),
    );

    register(
        "file/append",
        Box::new(|args: &[Value]| {
            if args.len() != 2 {
                return Err(SemaError::arity("file/append", "2", args.len()));
            }
            let path = args.str_at(0, "file/append")?;
            let path = &normalize_path(path)?;
            let content = args.str_at(1, "file/append")?;
            let combined_len = VFS
                .with(|vfs| vfs.borrow().get(path.as_str()).map_or(0, |s| s.len()))
                + content.len();
            vfs_check_quota(path, combined_len)?;
            VFS.with(|vfs| {
                let mut map = vfs.borrow_mut();
                map.entry(path.to_string())
                    .and_modify(|existing| existing.push_str(content))
                    .or_insert_with(|| content.to_string());
            });
            vfs_register_parent_dirs(path);
            Ok(Value::nil())
        }),
    );

    register(
        "file/copy",
        Box::new(|args: &[Value]| {
            if args.len() != 2 {
                return Err(SemaError::arity("file/copy", "2", args.len()));
            }
            let src = args.str_at(0, "file/copy")?;
            let src = &normalize_path(src)?;
            let dest = args.str_at(1, "file/copy")?;
            let dest = &normalize_path(dest)?;
            VFS.with(|vfs| {
                let map = vfs.borrow();
                match map.get(src.as_str()) {
                    Some(content) => {
                        let content = content.clone();
                        drop(map);
                        vfs_check_quota(dest, content.len())?;
                        let mut map = vfs.borrow_mut();
                        map.insert(dest.to_string(), content.clone());
                        drop(map);
                        vfs_register_parent_dirs(dest);
                        Ok(Value::nil())
                    }
                    None => Err(SemaError::Io(format!(
                        "file/copy {src} -> {dest}: No such file"
                    ))),
                }
            })
        }),
    );

    register(
        "file/read-lines",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("file/read-lines", "1", args.len()));
            }
            let path = args.str_at(0, "file/read-lines")?;
            let path = &normalize_path(path)?;
            VFS.with(|vfs| match vfs.borrow().get(path.as_str()) {
                Some(content) => {
                    let lines: Vec<Value> = content.split('\n').map(Value::string).collect();
                    Ok(Value::list(lines))
                }
                None => Err(SemaError::Io(format!(
                    "file/read-lines {path}: No such file"
                ))),
            })
        }),
    );

    register(
        "file/write-lines",
        Box::new(|args: &[Value]| {
            if args.len() != 2 {
                return Err(SemaError::arity("file/write-lines", "2", args.len()));
            }
            let path = args.str_at(0, "file/write-lines")?;
            let path = &normalize_path(path)?;
            let lines = args.seq_at(1, "file/write-lines")?;
            let strs: Vec<String> = lines
                .iter()
                .map(|v| {
                    if let Some(s) = v.as_str() {
                        s.to_string()
                    } else {
                        v.to_string()
                    }
                })
                .collect();
            let content = strs.join("\n");
            vfs_check_quota(path, content.len())?;
            VFS.with(|vfs| {
                vfs.borrow_mut().insert(path.to_string(), content);
            });
            vfs_register_parent_dirs(path);
            Ok(Value::nil())
        }),
    );

    register(
        "file/info",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("file/info", "1", args.len()));
            }
            let path = args.str_at(0, "file/info")?;
            let path = &normalize_path(path)?;
            let is_file = VFS.with(|vfs| vfs.borrow().contains_key(path));
            let is_dir = VFS_DIRS.with(|dirs| dirs.borrow().contains(path));
            if !is_file && !is_dir {
                return Err(SemaError::Io(format!(
                    "file/info {path}: No such file or directory"
                )));
            }
            let size = if is_file {
                VFS.with(|vfs| vfs.borrow().get(path).map(|c| c.len() as i64).unwrap_or(0))
            } else {
                0
            };
            let mut map = BTreeMap::new();
            map.insert(Value::keyword("size"), Value::int(size));
            map.insert(Value::keyword("is-dir"), Value::bool(is_dir));
            map.insert(Value::keyword("is-file"), Value::bool(is_file));
            Ok(Value::map(map))
        }),
    );

    // --- IO shims unsupported in WASM ---

    register(
        "read-line",
        Box::new(|_args: &[Value]| Err(SemaError::eval("read-line not supported in WASM"))),
    );

    register(
        "read-stdin",
        Box::new(|_args: &[Value]| Err(SemaError::eval("read-stdin not supported in WASM"))),
    );

    register(
        "shell",
        Box::new(|_args: &[Value]| Err(SemaError::eval("shell not supported in WASM"))),
    );

    // --- Reader/parser functions ---

    register(
        "load",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("load", "1", args.len()));
            }
            let path = args.str_at(0, "load")?;
            VFS.with(|vfs| match vfs.borrow().get(path) {
                Some(content) => {
                    let exprs = sema_reader::read_many(content)?;
                    Ok(Value::list(exprs))
                }
                None => Err(SemaError::Io(format!("load {path}: No such file"))),
            })
        }),
    );

    register(
        "read",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("read", "1", args.len()));
            }
            let s = args.str_at(0, "read")?;
            sema_reader::read(s)
        }),
    );

    register(
        "read-many",
        Box::new(|args: &[Value]| {
            if args.len() != 1 {
                return Err(SemaError::arity("read-many", "1", args.len()));
            }
            let s = args.str_at(0, "read-many")?;
            let exprs = sema_reader::read_many(s)?;
            Ok(Value::list(exprs))
        }),
    );

    register(
        "error",
        Box::new(|args: &[Value]| {
            if args.is_empty() {
                return Err(SemaError::eval("error called with no message"));
            }
            let msg = if let Some(s) = args[0].as_str() {
                s.to_string()
            } else {
                args[0].to_string()
            };
            Err(SemaError::eval(msg))
        }),
    );
}

/// Bridges one [`WasmInterpreter::eval_promise`] call into the compatibility
/// `{"value":...,"output":[...],"error":...}` JSON shape shared by
/// `evalAsync`, `evalVMAsync`, and `runEntryAsync`.
///
/// Registers a private root-tagged output capture for the duration of one
/// call. Captures subscribe beside the public `setPromiseOutputSink`, so
/// concurrent compatibility calls cannot replace or restore each other's
/// output routing.
struct PromiseCapture {
    collected: Rc<output::PromiseOutputCapture>,
    _on_root_closure: Closure<dyn FnMut(f64)>,
    on_root_js: JsValue,
}

impl PromiseCapture {
    fn install(driver: &Rc<driver::PromiseDriver>) -> Self {
        let collected = driver.capture_output();

        let on_root_capture = Rc::clone(&collected);
        let on_root_closure = Closure::wrap(Box::new(move |root_id: f64| {
            on_root_capture.set_root(root_id as u64);
        }) as Box<dyn FnMut(f64)>);
        let on_root_js: JsValue = on_root_closure
            .as_ref()
            .unchecked_ref::<js_sys::Function>()
            .clone()
            .into();

        Self {
            collected,
            _on_root_closure: on_root_closure,
            on_root_js,
        }
    }

    /// The `on_root_id` callback argument to pass to `eval_promise`.
    fn on_root_id(&self) -> JsValue {
        self.on_root_js.clone()
    }

    /// Await `promise` to settlement and build the compatibility JSON result
    /// from the resolved/rejected value plus this call's root-tagged output.
    async fn await_as_old_json(self, promise: js_sys::Promise) -> JsValue {
        let settled = JsFuture::from(promise).await;
        let output_lines = self.collected.take_lines();
        let output_json = output_lines
            .iter()
            .map(|s| format!("\"{}\"", escape_json(s)))
            .collect::<Vec<_>>()
            .join(",");

        let json_str = match settled {
            Ok(value) => {
                let val_str = match value.as_string() {
                    Some(s) => format!("\"{}\"", escape_json(&s)),
                    None => "null".to_string(),
                };
                format!("{{\"value\":{val_str},\"output\":[{output_json}],\"error\":null}}")
            }
            Err(err) => {
                let message = js_err(&err);
                format!(
                    "{{\"value\":null,\"output\":[{output_json}],\"error\":\"{}\"}}",
                    escape_json(&message)
                )
            }
        };
        js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
    }
}

#[wasm_bindgen(js_name = SemaInterpreter)]
pub struct WasmInterpreter {
    // `Rc` (not a bare `Interpreter`) so `evalPromise` (`driver.rs`) can share
    // it with the macrotask driver's callback, which runs detached from any
    // JS call stack / `&self` borrow. Every existing method's `self.inner.foo()`
    // call keeps compiling unchanged (`Rc<T>` derefs transparently to `T`).
    inner: std::rc::Rc<sema_eval::Interpreter>,
    promise_driver: std::rc::Rc<driver::PromiseDriver>,
    callback_handles: std::rc::Rc<RefCell<BTreeMap<u32, Value>>>,
    callback_ids_by_value: std::rc::Rc<RefCell<BTreeMap<u64, u32>>>,
    next_callback_id: std::rc::Rc<Cell<u32>>,
}

impl Drop for WasmInterpreter {
    fn drop(&mut self) {
        if let LegacyStopAction::Cancel(session) = request_legacy_debug_stop(&self.inner) {
            let _ = session
                .handle
                .cancel(sema_core::runtime::CancelReason::HostStop);
        }
    }
}

impl Default for WasmInterpreter {
    fn default() -> Self {
        Self::new()
    }
}

/// Summary of a loaded web archive: entry point, embedded file count, and the
/// optional `sema-version` / `build-target` / `build-timestamp` metadata.
type LoadedArchiveInfo = (
    String,
    usize,
    Option<String>,
    Option<String>,
    Option<String>,
);

#[wasm_bindgen(js_class = SemaInterpreter)]
impl WasmInterpreter {
    #[wasm_bindgen(constructor)]
    pub fn new() -> WasmInterpreter {
        // Promise-based HTTP parks on an External wait, so the WASM interpreter
        // needs the browser-backed executor rather than the platform-default
        // NullExecutor.
        let interp =
            sema_eval::Interpreter::new_with_executor(std::sync::Arc::new(driver::WasmExecutor));

        // Override print/println/display with our buffer-based versions
        register_wasm_io(&interp.global_env);

        // Set eval step limit to prevent infinite loops from crashing the browser tab.
        // 10M steps is enough for complex examples but prevents runaway computation.
        interp.ctx.set_eval_step_limit(10_000_000);

        let inner = std::rc::Rc::new(interp);
        WasmInterpreter {
            promise_driver: driver::PromiseDriver::new(std::rc::Rc::clone(&inner)),
            inner,
            callback_handles: std::rc::Rc::new(RefCell::new(BTreeMap::new())),
            callback_ids_by_value: std::rc::Rc::new(RefCell::new(BTreeMap::new())),
            next_callback_id: std::rc::Rc::new(Cell::new(1)),
        }
    }

    /// Evaluate code, returns JSON: {"value": "...", "output": ["...", ...], "error": null}
    /// or {"value": null, "output": [...], "error": "..."}
    pub fn eval(&self, code: &str) -> JsValue {
        OUTPUT.with(|o| o.borrow_mut().clear());
        LINE_BUF.with(|b| b.borrow_mut().clear());

        let result = self.inner.eval_str_in_global(code);
        eval_result_envelope_with(result.as_ref(), |val| format!("{val}"))
    }

    /// Evaluate `code` as ONE root on the unified runtime and return a
    /// `Promise` that resolves with its printed value (or `null`) and rejects
    /// with an `Error` on failure. The body runs once; `async/sleep` and
    /// `http/get` suspend the root in place. Output is
    /// NOT included in the resolved value: install `setPromiseOutputSink` to
    /// receive this root's `println`/`print-err` output, tagged with its
    /// root id, as it happens.
    ///
    /// `on_root_id`, if a function, is called SYNCHRONOUSLY (before this
    /// method returns) with the new root's id as a JS `number` — the only way
    /// a caller can learn it in time to route a later [`Self::cancel_root`]
    /// call at the exact root this call submitted. The playground worker
    /// protocol uses this to implement "Stop". Pass
    /// `null`/`undefined` to skip.
    #[wasm_bindgen(js_name = evalPromise)]
    pub fn eval_promise(&self, code: &str, on_root_id: JsValue) -> js_sys::Promise {
        let driver = Rc::clone(&self.promise_driver);
        let code = code.to_string();
        let on_root_id = on_root_id.dyn_into::<js_sys::Function>().ok();
        js_sys::Promise::new(&mut |resolve, reject| {
            driver::submit(&driver, &code, resolve, reject, on_root_id.clone());
        })
    }

    /// Request cancellation of the root whose id was reported by
    /// [`Self::eval_promise`]'s `on_root_id` callback. Returns `false` if no
    /// pending `evalPromise` root matches `root_id` (already settled, or
    /// never existed) — a harmless no-op, same liveness contract as the
    /// underlying `RuntimeCommandHandle::cancel_root`. It only accepts roots
    /// registered with this Promise driver.
    #[wasm_bindgen(js_name = cancelRoot)]
    pub fn cancel_root(&self, root_id: f64) -> bool {
        driver::cancel_root(&self.promise_driver, root_id)
    }

    /// Install (or clear, passing `null`/`undefined`) the JS callback that
    /// receives `evalPromise` roots' output as `(rootId, stream, text)`,
    /// where `stream` is `"stdout"` or `"stderr"`. `text` is a raw write, not a
    /// line: `println` sends its text and then `"\n"`, and `display` sends no
    /// newline. Independent of
    /// `setOutputSink` (the synchronous line-batched sink) — the two never
    /// observe each other's output.
    #[wasm_bindgen(js_name = setPromiseOutputSink)]
    pub fn set_promise_output_sink(&self, sink: JsValue) {
        self.promise_driver
            .set_output_sink(sink.dyn_into::<js_sys::Function>().ok());
    }

    /// Shared body for the compatibility `evalAsync`, `evalVMAsync`, and
    /// `runEntryAsync` entry points. Submits `src` as one root via
    /// [`Self::eval_promise`] and awaits it, so
    /// `http/get`/`async/sleep` inside it get the real, single-execution
    /// runtime-ABI suspend (no replay or blocking host wait) — but rebuilds
    /// their `{"value":...,"output":[...],"error":...}` JSON shape these
    /// callers (the playground's `?no-worker` fallback, `sema-web.js`) still
    /// expect, so this is a behavior-preserving wrapper, not a signature
    /// change.
    ///
    /// Output capture: `eval_promise` only delivers a root's output through
    /// the interpreter's `setPromiseOutputSink` channel, tagged by root id — there is
    /// no way to "read it back" after the fact (a real `setPromiseOutputSink`
    /// caller, if any, would already have drained it by the next drive turn).
    /// This installs a private `Closure`-backed sink for the duration of the
    /// call that only collects lines tagged with THIS call's root id. The
    /// capture is independent of the public `setPromiseOutputSink`, so
    /// concurrent calls retain their own routing and the public sink receives
    /// every event throughout.
    ///
    /// Error fidelity: `eval_promise` rejects with a plain JS `Error`, but
    /// `driver::reject_with_error` bakes the full inner message + stack trace
    /// + hint + note into its `.message`, so extracting that text reproduces
    /// the compatibility entry points' `"error"` field exactly.
    async fn eval_once_via_promise_seam(&self, code: &str) -> JsValue {
        let capture = PromiseCapture::install(&self.promise_driver);
        let promise = self.eval_promise(code, capture.on_root_id());
        capture.await_as_old_json(promise).await
    }

    /// Like [`Self::eval_once_via_promise_seam`], but the submission itself
    /// (the ONLY synchronous part of an `eval_promise` call — see that
    /// method's doc) runs with `path` pushed as the current file, so a
    /// source-text archive entry gets correct relative-import resolution and
    /// stack-trace file attribution — matching what
    /// `run_embedded_entry_result`'s direct-eval path did with
    /// `push_file_path`/`pop_file_path`. Used only by `runEntryAsync`'s
    /// source-file branch; a precompiled bytecode entry has no
    /// submit-a-root equivalent and stays on the direct single-execution path.
    async fn eval_once_via_promise_seam_at_path(
        &self,
        code: &str,
        path: &std::path::Path,
    ) -> JsValue {
        let capture = PromiseCapture::install(&self.promise_driver);
        self.inner.ctx.push_file_path(path.to_path_buf());
        let promise = self.eval_promise(code, capture.on_root_id());
        self.inner.ctx.pop_file_path();
        capture.await_as_old_json(promise).await
    }

    /// Await an already-submitted root through this interpreter's macrotask
    /// driver while preserving the compatibility JSON/output shape. Used by
    /// precompiled archive entries, whose deserialized VM must not be rebuilt
    /// or executed through the synchronous host boundary.
    async fn await_submitted_root_via_promise_seam(
        &self,
        handle: sema_vm::runtime::RootHandle,
    ) -> JsValue {
        let capture = PromiseCapture::install(&self.promise_driver);
        let driver = Rc::clone(&self.promise_driver);
        let on_root = capture.on_root_id().dyn_into::<js_sys::Function>().ok();
        let mut handle = Some(handle);
        let promise = js_sys::Promise::new(&mut move |resolve, reject| {
            if let Some(handle) = handle.take() {
                driver::adopt(&driver, handle, resolve, reject, on_root.clone());
            } else {
                let error = js_sys::Error::new("archive root was already adopted");
                let _ = reject.call1(&JsValue::NULL, &error);
            }
        });
        capture.await_as_old_json(promise).await
    }

    /// Evaluate in the global env so defines persist
    #[wasm_bindgen(js_name = evalGlobal)]
    pub fn eval_global(&self, code: &str) -> JsValue {
        OUTPUT.with(|o| o.borrow_mut().clear());
        LINE_BUF.with(|b| b.borrow_mut().clear());

        eval_result_envelope(self.inner.eval_str_in_global(code))
    }

    /// Evaluate code via the bytecode VM, returns same JSON format as eval_global
    #[wasm_bindgen(js_name = evalVM)]
    pub fn eval_vm(&self, code: &str) -> JsValue {
        OUTPUT.with(|o| o.borrow_mut().clear());
        LINE_BUF.with(|b| b.borrow_mut().clear());

        eval_result_envelope(self.inner.eval_str_compiled(code))
    }

    /// Evaluate code with real (single-execution) async HTTP/sleep support in
    /// the persistent global env (top-level defines persist across calls).
    ///
    /// A thin Promise-returning wrapper over [`Self::eval_promise`], kept as
    /// its own entry point so existing JS callers
    /// (`sema-web.js`, the playground's `?no-worker` fallback) don't have to
    /// change; the program body is submitted as ONE root and never replayed.
    /// See [`Self::eval_once_via_promise_seam`].
    #[wasm_bindgen(js_name = evalAsync)]
    pub async fn eval_async(&self, code: &str) -> JsValue {
        self.eval_once_via_promise_seam(code).await
    }

    /// Evaluate code with real (single-execution) async HTTP/sleep support
    /// (bytecode VM). See [`Self::eval_async`] — identical wrapper; kept as a
    /// separate name for the same JS-compat reason.
    #[wasm_bindgen(js_name = evalVMAsync)]
    pub async fn eval_vm_async(&self, code: &str) -> JsValue {
        self.eval_once_via_promise_seam(code).await
    }

    /// Start a per-interpreter, Promise-driven debug session. The returned
    /// Promise settles only at a stable stop or terminal outcome; timer/HTTP
    /// waits yield to the browser and resume the same runtime root.
    #[wasm_bindgen(js_name = debugStartPromise)]
    pub fn debug_start_promise(
        &self,
        code: &str,
        breakpoint_lines: &js_sys::Array,
    ) -> js_sys::Promise {
        let reservation = match driver::reserve_promise_admission(&self.promise_driver) {
            Ok(reservation) => reservation,
            Err(message) => return js_sys::Promise::resolve(&self.debug_error_str(message)),
        };
        if driver::debug_action_is_driving(&self.promise_driver) {
            return js_sys::Promise::resolve(
                &self.debug_error_str("A Promise debug action is already running"),
            );
        }
        self.inner.ctx.eval_steps.set(0);
        let bp_lines: Vec<u32> = breakpoint_lines
            .iter()
            .filter_map(|value| value.as_f64().map(|line| line as u32))
            .collect();
        let (exprs, spans) = match sema_reader::read_many_with_spans(code) {
            Ok(parsed) => parsed,
            Err(error) => return js_sys::Promise::resolve(&self.debug_error_result(&error)),
        };
        self.inner.ctx.merge_span_table(spans);
        if exprs.is_empty() {
            return js_sys::Promise::resolve(&self.debug_finished_result(&sema_core::Value::nil()));
        }
        let expanded: Vec<_> = match self.inner.expand_for_vm_batch(&exprs) {
            Ok(values) => values.into_iter().filter(|value| !value.is_nil()).collect(),
            Err(error) => return js_sys::Promise::resolve(&self.debug_error_result(&error)),
        };
        if expanded.is_empty() {
            return js_sys::Promise::resolve(&self.debug_finished_result(&sema_core::Value::nil()));
        }

        let source_file = std::path::PathBuf::from("<playground>");
        let span_map = self.inner.ctx.span_table.borrow().clone();
        let program = match sema_vm::compile_program_with_spans(
            &expanded,
            &span_map,
            Some(source_file.clone()),
        ) {
            Ok(program) => program,
            Err(error) => return js_sys::Promise::resolve(&self.debug_error_result(&error)),
        };
        let valid_lines = sema_vm::valid_breakpoint_lines(&program.closure, &program.functions);
        let snapped: Vec<u32> = bp_lines
            .iter()
            .filter_map(|line| sema_vm::snap_breakpoint_line(*line, &valid_lines))
            .collect();
        let mut vm = match sema_vm::VM::new(
            self.inner.global_env.clone(),
            program.functions,
            &[],
            program.main_cache_slots,
        ) {
            Ok(vm) => vm,
            Err(error) => {
                return js_sys::Promise::resolve(
                    &self.debug_error_str(&format!("VM init error: {error}")),
                );
            }
        };
        vm.seed_main_frame(program.closure);

        let mut debug = sema_vm::DebugState::new_headless();
        debug
            .valid_breakpoint_lines
            .insert(source_file.clone(), valid_lines.clone());
        if !snapped.is_empty() {
            debug.set_breakpoints(&source_file, &snapped);
        }
        debug.step_mode = if snapped.is_empty() {
            sema_vm::StepMode::StepInto
        } else {
            sema_vm::StepMode::Continue
        };
        debug.instructions_remaining = WASM_DEBUG_INSTRUCTION_BUDGET;
        if let Err(message) = reservation.ensure_pending() {
            return js_sys::Promise::resolve(&self.debug_error_str(message));
        }
        driver::start_debug(&self.promise_driver, vm, debug, valid_lines, snapped)
    }

    #[wasm_bindgen(js_name = debugContinuePromise)]
    pub fn debug_continue_promise(&self) -> js_sys::Promise {
        driver::resume_debug(&self.promise_driver, sema_vm::StepMode::Continue)
    }

    #[wasm_bindgen(js_name = debugStepIntoPromise)]
    pub fn debug_step_into_promise(&self) -> js_sys::Promise {
        driver::resume_debug(&self.promise_driver, sema_vm::StepMode::StepInto)
    }

    #[wasm_bindgen(js_name = debugStepOverPromise)]
    pub fn debug_step_over_promise(&self) -> js_sys::Promise {
        driver::resume_debug(&self.promise_driver, sema_vm::StepMode::StepOver)
    }

    #[wasm_bindgen(js_name = debugStepOutPromise)]
    pub fn debug_step_out_promise(&self) -> js_sys::Promise {
        driver::resume_debug(&self.promise_driver, sema_vm::StepMode::StepOut)
    }

    #[wasm_bindgen(js_name = debugStopPromise)]
    pub fn debug_stop_promise(&self) -> bool {
        driver::stop_debug(&self.promise_driver)
    }

    #[wasm_bindgen(js_name = debugGetLocalsPromise)]
    pub fn debug_get_locals_promise(&self) -> JsValue {
        driver::debug_locals(&self.promise_driver)
    }

    #[wasm_bindgen(js_name = debugGetStackTracePromise)]
    pub fn debug_get_stack_trace_promise(&self) -> JsValue {
        driver::debug_stack_trace(&self.promise_driver)
    }

    #[wasm_bindgen(js_name = debugSetBreakpointsPromise)]
    pub fn debug_set_breakpoints_promise(&self, lines: &js_sys::Array) -> bool {
        let lines: Vec<u32> = lines
            .iter()
            .filter_map(|value| value.as_f64().map(|line| line as u32))
            .collect();
        driver::set_debug_breakpoints(&self.promise_driver, &lines)
    }

    #[wasm_bindgen(js_name = debugIsActivePromise)]
    pub fn debug_is_active_promise(&self) -> bool {
        driver::debug_is_active(&self.promise_driver)
    }

    /// Start a debug session. Compiles the code, sets breakpoints on given lines,
    /// and runs until the first stop or completion.
    /// Returns JSON: { status: "stopped"|"finished"|"error", ... }
    #[wasm_bindgen(js_name = debugStart)]
    pub fn debug_start(&self, code: &str, breakpoint_lines: &js_sys::Array) -> JsValue {
        if self.promise_driver.blocks_legacy_debug_start() {
            return self.debug_error_str(
                "the synchronous debugger cannot start while Promise-driven execution is active on this interpreter",
            );
        }
        let (mut start_reservation, replaced_session) =
            match reserve_legacy_debug_start(&self.inner) {
                Ok(reservation) => reservation,
                Err(message) => return self.debug_error_str(message),
            };
        if let Some(session) = replaced_session {
            cancel_debug_root(self.inner.runtime(), &session.handle);
        }
        if let Err(message) = start_reservation.ensure_pending() {
            return self.debug_error_str(message);
        }
        // The debugger always executes on the VM, so a `(load ...)` runs the
        // loaded body on the VM regardless of which eval the playground ran last.
        OUTPUT.with(|o| o.borrow_mut().clear());
        LINE_BUF.with(|b| b.borrow_mut().clear());
        // Reset the loop-guard step counter so the limit is per debug session.
        self.inner.ctx.eval_steps.set(0);

        let bp_lines: Vec<u32> = breakpoint_lines
            .iter()
            .filter_map(|v| v.as_f64().map(|n| n as u32))
            .collect();

        // Parse
        let (exprs, spans) = match sema_reader::read_many_with_spans(code) {
            Ok(r) => r,
            Err(e) => return self.debug_error_result(&e),
        };
        self.inner.ctx.merge_span_table(spans);
        if exprs.is_empty() {
            return self.debug_finished_result(&sema_core::Value::nil());
        }

        // Expand macros
        let expanded: Vec<_> = match self.inner.expand_for_vm_batch(&exprs) {
            Ok(v) => v.into_iter().filter(|e| !e.is_nil()).collect(),
            Err(e) => return self.debug_error_result(&e),
        };
        if let Err(message) = start_reservation.ensure_pending() {
            return self.debug_error_str(message);
        }
        if expanded.is_empty() {
            return self.debug_finished_result(&sema_core::Value::nil());
        }

        // Compile with spans and source file for breakpoint matching
        let source_file = std::path::PathBuf::from("<playground>");
        let span_map = self.inner.ctx.span_table.borrow().clone();
        let prog = match sema_vm::compile_program_with_spans(
            &expanded,
            &span_map,
            Some(source_file.clone()),
        ) {
            Ok(r) => r,
            Err(e) => return self.debug_error_result(&e),
        };

        // Extract valid breakpoint lines from compiled spans
        let valid_lines = sema_vm::valid_breakpoint_lines(&prog.closure, &prog.functions);

        // Snap requested breakpoints to valid lines
        let snapped_bp_lines: Vec<u32> = bp_lines
            .iter()
            .filter_map(|&line| sema_vm::snap_breakpoint_line(line, &valid_lines))
            .collect();

        let mut vm = match sema_vm::VM::new(
            self.inner.global_env.clone(),
            prog.functions,
            &[],
            prog.main_cache_slots,
        ) {
            Ok(vm) => vm,
            Err(e) => return JsValue::from_str(&format!("VM init error: {e}")),
        };
        vm.seed_main_frame(prog.closure);

        let runtime = self.inner.runtime();
        if let Err(message) = start_reservation.ensure_pending() {
            return self.debug_error_str(message);
        }
        if runtime.is_debug_paused() {
            return self.debug_error_str("Another debug session is already paused");
        }

        let mut debug = sema_vm::DebugState::new_headless();
        debug
            .valid_breakpoint_lines
            .insert(source_file.clone(), valid_lines.clone());

        // Set snapped breakpoints
        if !snapped_bp_lines.is_empty() {
            debug.set_breakpoints(&source_file, &snapped_bp_lines);
        }

        // If breakpoints are set, run straight to the first one. With no
        // breakpoints, stop on entry so the user can step from the top
        // (otherwise Debug would behave identically to Run).
        debug.step_mode = if snapped_bp_lines.is_empty() {
            sema_vm::StepMode::StepInto
        } else {
            sema_vm::StepMode::Continue
        };
        debug.instructions_remaining = WASM_DEBUG_INSTRUCTION_BUDGET;

        // Helper: attach validLines and breakpoints to a debug response
        let attach_bp_info = |result: JsValue| -> JsValue {
            let valid_arr = js_sys::Array::new();
            for &l in &valid_lines {
                valid_arr.push(&JsValue::from_f64(l as f64));
            }
            let bp_arr = js_sys::Array::new();
            for &l in &snapped_bp_lines {
                bp_arr.push(&JsValue::from_f64(l as f64));
            }
            let _ = js_sys::Reflect::set(&result, &JsValue::from_str("validLines"), &valid_arr);
            let _ = js_sys::Reflect::set(&result, &JsValue::from_str("breakpoints"), &bp_arr);
            result
        };

        // Submit the seeded VM as a fresh root on the interpreter's persistent
        // runtime and drive to the first stop/settlement under the debug session.
        let handle = match runtime.submit_root(vm) {
            Ok(handle) => handle,
            Err(e) => return self.debug_error_str(&format!("debug root submission failed: {e:?}")),
        };
        let session = Box::new(DebugSession {
            owner: Rc::downgrade(&self.inner),
            debug,
            handle,
        });
        if let Err(session) = start_reservation.activate(session) {
            cancel_debug_root(runtime, &session.handle);
            return self
                .debug_error_str("synchronous debug start was stopped before root activation");
        }
        attach_bp_info(self.debug_drive())
    }

    /// Drive the interpreter's runtime under the active session's `DebugState`
    /// until it hits a cooperative debug stop or the root settles. Each turn runs
    /// under an `ActiveDebugGuard` so `run_parked_quantum` runs the debug-aware
    /// quantum; `DriveState::DebugStopped` becomes a "stopped" response, root
    /// settlement a "finished"/"error" response. On finish/error the session is
    /// cleared. Bounded so a pathological program returns "yielded" rather than
    /// spinning the browser thread.
    fn debug_drive(&self) -> JsValue {
        let Some(mut session) = take_legacy_debug_session_for_drive(&self.inner) else {
            return self.debug_error_str("No active debug session for this interpreter");
        };
        let runtime = self.inner.runtime();
        let root = session.handle.id();
        let budget = sema_vm::runtime::DriveBudget::host_default();
        for _ in 0..4_096 {
            match session.handle.poll_result() {
                sema_vm::runtime::RootPoll::Ready(settlement) => {
                    clear_legacy_drive_reservation(&self.inner, root);
                    return match &settlement.outcome {
                        sema_core::runtime::TaskOutcome::Returned(value) => {
                            self.debug_finished_result(value)
                        }
                        sema_core::runtime::TaskOutcome::Failed(error) => {
                            self.debug_error_result(error)
                        }
                        sema_core::runtime::TaskOutcome::Cancelled(reason) => {
                            self.debug_error_str(&format!("debug run cancelled: {reason:?}"))
                        }
                    };
                }
                sema_vm::runtime::RootPoll::Pending => {}
                sema_vm::runtime::RootPoll::Aborted(fault) => {
                    clear_legacy_drive_reservation(&self.inner, root);
                    return self.debug_error_str(&format!("debug root aborted: {fault:?}"));
                }
                sema_vm::runtime::RootPoll::RuntimeDropped
                | sema_vm::runtime::RootPoll::InvariantViolation => {
                    clear_legacy_drive_reservation(&self.inner, root);
                    return self.debug_error_str("debug runtime invariant violation");
                }
            }

            session.debug.instructions_remaining = WASM_DEBUG_INSTRUCTION_BUDGET;
            let state = {
                let _guard = sema_vm::ActiveDebugGuard::enter_for_root(&mut session.debug, root);
                runtime.drive(&budget)
            };
            let state = match state {
                Ok(state) => state,
                Err(fault) => {
                    clear_legacy_drive_reservation(&self.inner, root);
                    return self.debug_error_str(&format!("runtime fault: {fault:?}"));
                }
            };

            match legacy_drive_reservation(&self.inner, root) {
                LegacyDriveReservation::Continue => {}
                LegacyDriveReservation::Stop => {
                    cancel_debug_root(runtime, &session.handle);
                    clear_legacy_drive_reservation(&self.inner, root);
                    return self.debug_error_str(
                        "synchronous debug run was stopped by a reentrant callback",
                    );
                }
                LegacyDriveReservation::Lost => {
                    cancel_debug_root(runtime, &session.handle);
                    clear_legacy_drive_reservation(&self.inner, root);
                    return self
                        .debug_error_str("synchronous debug run lost its ownership reservation");
                }
            }

            match state {
                sema_vm::runtime::DriveState::DebugStopped {
                    root: stopped_root,
                    info,
                    ..
                } if stopped_root == root => {
                    let result = self.debug_stopped_result(&info);
                    return match restore_legacy_debug_session_after_drive(&self.inner, session) {
                        Ok(()) => result,
                        Err(session) => {
                            cancel_debug_root(runtime, &session.handle);
                            clear_legacy_drive_reservation(&self.inner, root);
                            self.debug_error_str(
                                "synchronous debug run could not restore its session",
                            )
                        }
                    };
                }
                sema_vm::runtime::DriveState::DebugStopped { .. } => {
                    cancel_debug_root(runtime, &session.handle);
                    clear_legacy_drive_reservation(&self.inner, root);
                    return self.debug_error_str(
                        "another debug root paused this runtime; use the Promise debugger methods",
                    );
                }
                sema_vm::runtime::DriveState::Progress { .. }
                | sema_vm::runtime::DriveState::Quiescent
                | sema_vm::runtime::DriveState::ShutdownComplete => {}
                sema_vm::runtime::DriveState::Idle { .. } => {
                    cancel_debug_root(runtime, &session.handle);
                    clear_legacy_drive_reservation(&self.inner, root);
                    return self.debug_error_str(
                        "synchronous debug APIs cannot suspend; use debugStartPromise and the Promise debugger methods",
                    );
                }
            }
        }

        match legacy_drive_reservation(&self.inner, root) {
            LegacyDriveReservation::Continue => {
                match restore_legacy_debug_session_after_drive(&self.inner, session) {
                    Ok(()) => self.debug_yielded_result(),
                    Err(session) => {
                        cancel_debug_root(runtime, &session.handle);
                        clear_legacy_drive_reservation(&self.inner, root);
                        self.debug_error_str("synchronous debug run could not restore its session")
                    }
                }
            }
            LegacyDriveReservation::Stop | LegacyDriveReservation::Lost => {
                cancel_debug_root(runtime, &session.handle);
                clear_legacy_drive_reservation(&self.inner, root);
                self.debug_error_str("synchronous debug run was stopped during execution")
            }
        }
    }

    #[wasm_bindgen(js_name = debugContinue)]
    pub fn debug_continue(&self) -> JsValue {
        self.debug_resume(sema_vm::StepMode::Continue)
    }

    #[wasm_bindgen(js_name = debugStepInto)]
    pub fn debug_step_into(&self) -> JsValue {
        self.debug_resume(sema_vm::StepMode::StepInto)
    }

    #[wasm_bindgen(js_name = debugStepOver)]
    pub fn debug_step_over(&self) -> JsValue {
        self.debug_resume(sema_vm::StepMode::StepOver)
    }

    #[wasm_bindgen(js_name = debugStepOut)]
    pub fn debug_step_out(&self) -> JsValue {
        self.debug_resume(sema_vm::StepMode::StepOut)
    }

    #[wasm_bindgen(js_name = debugPoll)]
    pub fn debug_poll(&self) -> JsValue {
        // Keep driving the runtime under the active session (the program yielded
        // back to JS on a prior turn); returns the same stopped/finished/yielded
        // mapping as the initial drive.
        if !legacy_debug_active_for(&self.inner) {
            return self.debug_error_str("No active debug session");
        }
        self.debug_drive()
    }

    #[wasm_bindgen(js_name = debugStop)]
    pub fn debug_stop(&self) {
        match request_legacy_debug_stop(&self.inner) {
            LegacyStopAction::Cancel(session) => {
                cancel_debug_root(self.inner.runtime(), &session.handle);
            }
            LegacyStopAction::Requested | LegacyStopAction::None => {}
        }
    }

    #[wasm_bindgen(js_name = debugGetLocals)]
    pub fn debug_get_locals(&self) -> JsValue {
        DEBUG_SESSION.with(|s| {
            let session = s.borrow();
            let Some(LegacyDebugSlot::Active(session)) = session.as_ref() else {
                return JsValue::NULL;
            };
            if !session.is_owned_by(&self.inner) {
                return JsValue::NULL;
            }
            // Inspect the paused task's own VM (its frames hold the task-locals);
            // it never leaves the runtime, so `with_paused_task_vm` borrows it in
            // place. Empty when nothing is paused.
            let locals = self
                .inner
                .runtime()
                .with_paused_root_vm(session.handle.id(), |tvm| {
                    let frame_idx = tvm.frame_count().saturating_sub(1);
                    tvm.debug_locals(frame_idx)
                })
                .unwrap_or_default();
            let arr = js_sys::Array::new();
            for var in &locals {
                let obj = js_sys::Object::new();
                let _ = js_sys::Reflect::set(&obj, &"name".into(), &JsValue::from_str(&var.name));
                let _ = js_sys::Reflect::set(&obj, &"value".into(), &JsValue::from_str(&var.value));
                let _ =
                    js_sys::Reflect::set(&obj, &"type".into(), &JsValue::from_str(&var.type_name));
                arr.push(&obj);
            }
            arr.into()
        })
    }

    #[wasm_bindgen(js_name = debugGetStackTrace)]
    pub fn debug_get_stack_trace(&self) -> JsValue {
        DEBUG_SESSION.with(|s| {
            let session = s.borrow();
            let Some(LegacyDebugSlot::Active(session)) = session.as_ref() else {
                return js_sys::Array::new().into();
            };
            if !session.is_owned_by(&self.inner) {
                return js_sys::Array::new().into();
            }
            // Mirror debug_get_locals: at an async stop, show the PAUSED TASK's
            // call stack (its VM is borrowed in place from the runtime).
            let frames = self
                .inner
                .runtime()
                .with_paused_root_vm(session.handle.id(), |tvm| tvm.debug_stack_trace())
                .unwrap_or_default();
            let arr = js_sys::Array::new();
            for frame in &frames {
                let obj = js_sys::Object::new();
                let _ = js_sys::Reflect::set(&obj, &"name".into(), &JsValue::from_str(&frame.name));
                let _ = js_sys::Reflect::set(
                    &obj,
                    &"line".into(),
                    &JsValue::from_f64(frame.line as f64),
                );
                let _ = js_sys::Reflect::set(
                    &obj,
                    &"column".into(),
                    &JsValue::from_f64(frame.column as f64),
                );
                arr.push(&obj);
            }
            arr.into()
        })
    }

    /// Compile code and return the set of lines that are valid breakpoint targets.
    /// Returns a JS array of line numbers (sorted). Returns empty array on parse/compile error.
    #[wasm_bindgen(js_name = getValidBreakpointLines)]
    pub fn get_valid_breakpoint_lines(&self, code: &str) -> js_sys::Array {
        let result = js_sys::Array::new();

        let (exprs, spans) = match sema_reader::read_many_with_spans(code) {
            Ok(r) => r,
            Err(_) => return result,
        };
        self.inner.ctx.merge_span_table(spans);
        if exprs.is_empty() {
            return result;
        }

        let expanded: Vec<_> = match self.inner.expand_for_vm_batch(&exprs) {
            Ok(v) => v.into_iter().filter(|e| !e.is_nil()).collect(),
            Err(_) => return result,
        };
        if expanded.is_empty() {
            return result;
        }

        let source_file = std::path::PathBuf::from("<playground>");
        let span_map = self.inner.ctx.span_table.borrow().clone();
        let prog =
            match sema_vm::compile_program_with_spans(&expanded, &span_map, Some(source_file)) {
                Ok(r) => r,
                Err(_) => return result,
            };

        for line in sema_vm::valid_breakpoint_lines(&prog.closure, &prog.functions) {
            result.push(&JsValue::from_f64(line as f64));
        }
        result
    }

    #[wasm_bindgen(js_name = debugSetBreakpoints)]
    pub fn debug_set_breakpoints(&self, lines: &js_sys::Array) {
        let bp_lines: Vec<u32> = lines
            .iter()
            .filter_map(|v| v.as_f64().map(|n| n as u32))
            .collect();
        DEBUG_SESSION.with(|s| {
            if let Some(LegacyDebugSlot::Active(sess)) = s.borrow_mut().as_mut() {
                if !sess.is_owned_by(&self.inner) {
                    return;
                }
                let file = std::path::PathBuf::from("<playground>");
                sess.debug.set_breakpoints(&file, &bp_lines);
            }
        });
    }

    #[wasm_bindgen(js_name = debugIsActive)]
    pub fn debug_is_active(&self) -> bool {
        legacy_debug_active_for(&self.inner)
    }

    /// Create interpreter with options: {stdlib: false, deny: ["network", "fs-write"]}
    #[wasm_bindgen(js_name = createWithOptions)]
    pub fn new_with_options(opts: JsValue) -> WasmInterpreter {
        let with_stdlib = js_sys::Reflect::get(&opts, &JsValue::from_str("stdlib"))
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let interp = if with_stdlib {
            // See the comment in `WasmInterpreter::new` on why every wasm
            // interpreter is built with `WasmExecutor`, not the platform
            // default.
            sema_eval::Interpreter::new_with_executor(std::sync::Arc::new(driver::WasmExecutor))
        } else {
            use std::rc::Rc;
            let env = sema_core::Env::new();
            let ctx = sema_core::EvalContext::new();
            sema_core::set_eval_callback(&ctx, sema_eval::eval_value_vm);
            sema_core::set_call_callback(&ctx, sema_eval::call_value);
            sema_core::set_call_owned_callback(&ctx, sema_eval::call_value_owned);
            let global_env = Rc::new(env);
            let ctx = Rc::new(ctx);
            sema_eval::Interpreter::from_parts_with_executor(
                global_env,
                ctx,
                std::sync::Arc::new(driver::WasmExecutor),
            )
        };

        register_wasm_io(&interp.global_env);
        interp.ctx.set_eval_step_limit(10_000_000);

        // Apply deny list: overwrite denied functions with PermissionDenied stubs
        if let Ok(deny_val) = js_sys::Reflect::get(&opts, &JsValue::from_str("deny")) {
            if let Some(deny_arr) = deny_val.dyn_ref::<js_sys::Array>() {
                let mut denied_caps: Vec<String> = Vec::new();
                for i in 0..deny_arr.length() {
                    if let Some(s) = deny_arr.get(i).as_string() {
                        denied_caps.push(s);
                    }
                }

                let deny_fns = |env: &Env, cap: &str, fn_names: &[&str]| {
                    for &name in fn_names {
                        let cap_name = cap.to_string();
                        let fn_name = name.to_string();
                        env.set(
                            sema_core::intern(name),
                            Value::native_fn(NativeFn::simple(name, move |_args| {
                                Err(SemaError::PermissionDenied {
                                    function: fn_name.clone(),
                                    capability: cap_name.clone(),
                                })
                            })),
                        );
                    }
                };

                for cap in &denied_caps {
                    match cap.as_str() {
                        "network" => deny_fns(
                            &interp.global_env,
                            "network",
                            &[
                                "http/get",
                                "http/post",
                                "http/put",
                                "http/delete",
                                "http/request",
                            ],
                        ),
                        "fs-read" => deny_fns(
                            &interp.global_env,
                            "fs-read",
                            &[
                                "file/read",
                                "file/exists?",
                                "file/list",
                                "file/is-directory?",
                                "file/is-file?",
                                "file/is-symlink?",
                            ],
                        ),
                        "fs-write" => deny_fns(
                            &interp.global_env,
                            "fs-write",
                            &[
                                "file/write",
                                "file/delete",
                                "file/rename",
                                "file/mkdir",
                                "file/append",
                            ],
                        ),
                        _ => {} // Unknown caps are silently ignored
                    }
                }
            }
        }

        let inner = std::rc::Rc::new(interp);
        WasmInterpreter {
            promise_driver: driver::PromiseDriver::new(std::rc::Rc::clone(&inner)),
            inner,
            callback_handles: std::rc::Rc::new(RefCell::new(BTreeMap::new())),
            callback_ids_by_value: std::rc::Rc::new(RefCell::new(BTreeMap::new())),
            next_callback_id: std::rc::Rc::new(Cell::new(1)),
        }
    }

    /// Register a JavaScript function callable from Sema code.
    #[wasm_bindgen(js_name = registerFunction)]
    pub fn register_fn(&self, name: &str, callback: &js_sys::Function) {
        use sema_core::{NativeFn, SemaError, Value};

        let callback = callback.clone();
        let fn_name = name.to_string();
        let callback_handles = self.callback_handles.clone();
        let callback_ids_by_value = self.callback_ids_by_value.clone();
        let next_callback_id = self.next_callback_id.clone();

        let native = NativeFn::simple(&fn_name, move |args: &[Value]| {
            // Pass native JS values
            let js_array = js_sys::Array::new();
            for arg in args {
                js_array.push(&sema_value_to_jsvalue_with_callbacks(
                    arg,
                    &callback_handles,
                    &callback_ids_by_value,
                    &next_callback_id,
                ));
            }

            let result = callback.apply(&JsValue::NULL, &js_array).map_err(|e| {
                let msg = e.as_string().unwrap_or_else(|| format!("{:?}", e));
                SemaError::eval(format!("JS callback error: {msg}"))
            })?;

            // Convert JS result back to Sema value
            js_value_to_sema_value_with_callbacks(&result, &callback_handles)
                .map_err(|e| SemaError::eval(e.as_string().unwrap_or_else(|| format!("{:?}", e))))
        });

        self.inner
            .global_env
            .set_str(name, Value::native_fn(native));
    }

    /// Call a Sema callable from a host (JS) boundary. Outside a runtime
    /// quantum this is the ordinary synchronous host path. Inside one — a JS
    /// callback fired from within a native while an eval is running, e.g. a
    /// `mount!` render or a component event re-render — the legacy path must
    /// not re-enter the VM, so the call drives through the scheduler-free
    /// restricted driver instead (waits and runtime requests fail cleanly
    /// rather than corrupting the active quantum).
    fn call_from_host(
        &self,
        func: &sema_core::Value,
        args: Vec<sema_core::Value>,
    ) -> Result<sema_core::Value, sema_core::SemaError> {
        let ctx = &self.inner.ctx;
        if ctx.runtime_quantum_active() || sema_core::in_runtime_quantum() {
            let policy = sema_vm::RestrictedRunPolicy {
                operation: "host callback invocation",
                suspension_error:
                    "host callback invocation cannot suspend; move async work to an event handler",
                instruction_limit: std::num::NonZeroUsize::new(64_000_000)
                    .expect("nonzero instruction limit"),
                transition_limit: std::num::NonZeroUsize::new(1_000_000)
                    .expect("nonzero transition limit"),
                deadline: None,
                cancellation: Default::default(),
            };
            let task_context = ctx.task_context().unwrap_or_default();
            sema_vm::call_value_restricted(ctx, task_context, func.clone(), args, policy)
        } else {
            sema_eval::call_value(ctx, func, &args)
        }
    }

    /// Invoke a named global function directly with JS arguments.
    ///
    /// This avoids reparsing source strings and works for functions
    /// installed in the global environment.
    #[wasm_bindgen(js_name = invokeGlobal)]
    pub fn invoke_global(&self, name: &str, args: &js_sys::Array) -> Result<JsValue, JsValue> {
        let spur = sema_core::intern(name);
        let func = self
            .inner
            .global_env
            .get(spur)
            .ok_or_else(|| JsValue::from_str(&format!("Unbound variable: {name}")))?;

        let mut sema_args = Vec::with_capacity(args.length() as usize);
        for arg in args.iter() {
            sema_args.push(js_value_to_sema_value_with_callbacks(
                &arg,
                &self.callback_handles,
            )?);
        }

        match self.call_from_host(&func, sema_args) {
            Ok(val) => Ok(sema_value_to_jsvalue_with_callbacks(
                &val,
                &self.callback_handles,
                &self.callback_ids_by_value,
                &self.next_callback_id,
            )),
            Err(e) => Err(JsValue::from_str(&e.format_plain())),
        }
    }

    /// Invoke a stored callback handle directly with JS arguments.
    #[wasm_bindgen(js_name = invokeCallback)]
    pub fn invoke_callback(
        &self,
        callback_id: u32,
        args: &js_sys::Array,
    ) -> Result<JsValue, JsValue> {
        let func = self
            .callback_handles
            .borrow()
            .get(&callback_id)
            .cloned()
            .ok_or_else(|| JsValue::from_str(&format!("Unknown callback handle: {callback_id}")))?;

        let mut sema_args = Vec::with_capacity(args.length() as usize);
        for arg in args.iter() {
            sema_args.push(js_value_to_sema_value_with_callbacks(
                &arg,
                &self.callback_handles,
            )?);
        }

        match self.call_from_host(&func, sema_args) {
            Ok(val) => Ok(sema_value_to_jsvalue_with_callbacks(
                &val,
                &self.callback_handles,
                &self.callback_ids_by_value,
                &self.next_callback_id,
            )),
            Err(e) => Err(JsValue::from_str(&e.format_plain())),
        }
    }

    /// Release a callback handle that was materialized for JS.
    #[wasm_bindgen(js_name = releaseCallback)]
    pub fn release_callback(&self, callback_id: u32) {
        if let Some(value) = self.callback_handles.borrow_mut().remove(&callback_id) {
            self.callback_ids_by_value
                .borrow_mut()
                .remove(&value.raw_bits());
        }
    }

    /// Inject a virtual module so that `(import "name")` resolves without a file.
    #[wasm_bindgen(js_name = preloadModule)]
    pub fn preload_module(&self, name: &str, source: &str) -> JsValue {
        use sema_core::{intern, resolve, Env, SemaError, Value};
        use std::collections::BTreeMap;

        let result = (|| -> Result<(), SemaError> {
            let (exprs, spans) = sema_reader::read_many_with_spans(source)
                .map_err(|e| SemaError::eval(format!("{e}")))?;
            self.inner.ctx.merge_span_table(spans);

            let module_env = std::rc::Rc::new(Env::with_parent(self.inner.global_env.clone()));
            self.inner.ctx.clear_module_exports();

            let empty_spans = std::collections::HashMap::new();
            let eval_result = sema_eval::eval_module_body_vm(
                &self.inner.ctx,
                &module_env,
                &exprs,
                &empty_spans,
                None,
            );

            let declared = self.inner.ctx.take_module_exports();
            eval_result?;
            let exports: BTreeMap<String, Value> = match declared {
                Some(names) => names
                    .iter()
                    .filter_map(|n| {
                        let spur = intern(n);
                        module_env.get_local(spur).map(|v| (n.clone(), v))
                    })
                    .collect(),
                None => {
                    let mut map = BTreeMap::new();
                    module_env.iter_bindings(|k, v| {
                        map.insert(resolve(k), v.clone());
                    });
                    map
                }
            };

            self.inner
                .ctx
                .cache_module(std::path::PathBuf::from(name), exports);
            Ok(())
        })();

        let json_str = match result {
            Ok(()) => r#"{"ok":true,"error":null}"#.to_string(),
            Err(e) => format!(
                r#"{{"ok":false,"error":"{}"}}"#,
                escape_json(&e.format_plain())
            ),
        };
        js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
    }

    /// Load a compiled web archive into the interpreter's embedded module table.
    #[wasm_bindgen(js_name = loadArchive)]
    pub fn load_archive(&self, archive_bytes: &[u8]) -> JsValue {
        let result = (|| -> Result<LoadedArchiveInfo, SemaError> {
            let archive = sema_core::archive::deserialize_archive_from_bytes(archive_bytes)
                .map_err(|e| SemaError::eval(format!("invalid archive: {e}")))?;

            let entry_point = Self::archive_metadata_value(&archive.metadata, "entry-point")
                .unwrap_or_else(|| "__main__.semac".to_string());
            let sema_version = Self::archive_metadata_value(&archive.metadata, "sema-version");
            let build_target = Self::archive_metadata_value(&archive.metadata, "build-target");
            let build_timestamp =
                Self::archive_metadata_value(&archive.metadata, "build-timestamp");

            Self::validate_web_archive_metadata(
                sema_version.as_deref(),
                build_target.as_deref(),
                &entry_point,
                archive.files.contains_key(&entry_point),
            )?;

            self.inner.ctx.clear_module_cache();
            self.inner.ctx.clear_embedded_files();
            for (path, bytes) in archive.files {
                self.inner
                    .ctx
                    .set_embedded_file(std::path::PathBuf::from(path), bytes);
            }

            Ok((
                entry_point,
                self.inner.ctx.embedded_files.borrow().len(),
                sema_version,
                build_target,
                build_timestamp,
            ))
        })();

        let json_str = match result {
            Ok((entry_point, file_count, sema_version, build_target, build_timestamp)) => format!(
                "{{\"ok\":true,\"entryPoint\":\"{}\",\"fileCount\":{},\"semaVersion\":{},\"buildTarget\":{},\"buildTimestamp\":{},\"error\":null}}",
                escape_json(&entry_point),
                file_count,
                Self::json_opt_str(sema_version.as_deref()),
                Self::json_opt_str(build_target.as_deref()),
                Self::json_opt_str(build_timestamp.as_deref()),
            ),
            Err(e) => format!(
                "{{\"ok\":false,\"entryPoint\":null,\"fileCount\":0,\"semaVersion\":null,\"buildTarget\":null,\"buildTimestamp\":null,\"error\":\"{}\"}}",
                escape_json(&e.format_plain())
            ),
        };
        js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
    }

    fn archive_metadata_value(
        metadata: &std::collections::HashMap<String, Vec<u8>>,
        key: &str,
    ) -> Option<String> {
        metadata
            .get(key)
            .and_then(|value| std::str::from_utf8(value).ok())
            .map(|value| value.to_string())
    }

    fn validate_web_archive_metadata(
        sema_version: Option<&str>,
        build_target: Option<&str>,
        entry_point: &str,
        has_entry_point: bool,
    ) -> Result<(), SemaError> {
        if let Some(target) = build_target {
            if target != "web" {
                return Err(SemaError::eval(format!(
                    "archive build target mismatch: expected web, got {target}"
                )));
            }
        }

        if let Some(version) = sema_version {
            let runtime_version = env!("CARGO_PKG_VERSION");
            if version != runtime_version {
                return Err(SemaError::eval(format!(
                    "archive version mismatch: built with Sema {version}, runtime is {runtime_version}"
                )));
            }
        }

        if !has_entry_point {
            return Err(SemaError::eval(format!(
                "archive entry point not found: {entry_point}"
            )));
        }

        Ok(())
    }

    fn json_opt_str(value: Option<&str>) -> String {
        match value {
            Some(value) => format!("\"{}\"", escape_json(value)),
            None => "null".to_string(),
        }
    }

    /// Execute an embedded archive entry path.
    #[wasm_bindgen(js_name = runEntry)]
    pub fn run_entry(&self, path: &str) -> JsValue {
        OUTPUT.with(|o| o.borrow_mut().clear());
        LINE_BUF.with(|b| b.borrow_mut().clear());

        match self.run_embedded_entry_result(path) {
            Ok(val) => self.eval_success_result(&val),
            Err(e) => self.eval_error_result(&e),
        }
    }

    /// Execute an embedded archive entry path with real (single-execution)
    /// async HTTP/sleep support.
    ///
    /// Source-text and precompiled entries are each submitted as one root and
    /// adopted by the same macrotask Promise driver. The program body never
    /// replays, and `http/get`/`async/sleep` resume the original root in place.
    #[wasm_bindgen(js_name = runEntryAsync)]
    pub async fn run_entry_async(&self, path: &str) -> JsValue {
        let entry_path = std::path::PathBuf::from(path);
        let bytes = match self.inner.ctx.get_embedded_file(&entry_path) {
            Some(bytes) => bytes,
            None => {
                return self.eval_error_result(&SemaError::eval(format!(
                    "embedded entry not found: {path}"
                )));
            }
        };

        if sema_vm::is_bytecode_file(&bytes) {
            if let Err(message) = driver::ensure_promise_admission(&self.promise_driver) {
                return self.eval_error_result(&SemaError::eval(message));
            }
            self.inner.ctx.push_file_path(entry_path.clone());
            let result = sema_vm::deserialize_from_bytes(&bytes).and_then(|compiled| {
                self.inner.submit_compile_result(
                    compiled,
                    sema_vm::runtime::RootOptions {
                        name: Some(entry_path.display().to_string()),
                        capture_output: true,
                    },
                )
            });
            self.inner.ctx.pop_file_path();
            return match result {
                Ok(handle) => self.await_submitted_root_via_promise_seam(handle).await,
                Err(error) => self.eval_error_result(&error),
            };
        }

        let source = match String::from_utf8(bytes) {
            Ok(source) => source,
            Err(e) => {
                return self.eval_error_result(&SemaError::eval(format!(
                    "embedded entry is not valid UTF-8: {e}"
                )));
            }
        };

        self.eval_once_via_promise_seam_at_path(&source, &entry_path)
            .await
    }

    /// Read a file from the virtual filesystem.
    #[wasm_bindgen(js_name = readFile)]
    pub fn read_file(&self, path: &str) -> JsValue {
        let path = match normalize_path(path) {
            Ok(p) => p,
            Err(_) => return JsValue::NULL,
        };
        VFS.with(|vfs| match vfs.borrow().get(&path) {
            Some(content) => JsValue::from_str(content),
            None => JsValue::NULL,
        })
    }

    /// Write a file to the virtual filesystem.
    #[wasm_bindgen(js_name = writeFile)]
    pub fn write_file(&self, path: &str, content: &str) -> JsValue {
        let path = match normalize_path(path) {
            Ok(p) => p,
            Err(e) => return JsValue::from_str(&e.format_plain()),
        };
        match vfs_check_quota(&path, content.len()) {
            Ok(()) => {
                VFS.with(|vfs| {
                    vfs.borrow_mut()
                        .insert(path.to_string(), content.to_string());
                });
                vfs_register_parent_dirs(&path);
                JsValue::NULL
            }
            Err(e) => JsValue::from_str(&e.format_plain()),
        }
    }

    /// Delete a file from the virtual filesystem. Returns true if the file existed.
    #[wasm_bindgen(js_name = deleteFile)]
    pub fn delete_file(&self, path: &str) -> bool {
        let path = match normalize_path(path) {
            Ok(p) => p,
            Err(_) => return false,
        };
        VFS.with(|vfs| vfs.borrow_mut().remove(&path).is_some())
    }

    /// List files and directories in the given directory path.
    #[wasm_bindgen(js_name = listFiles)]
    pub fn list_files(&self, dir: &str) -> JsValue {
        let dir = match normalize_path(dir) {
            Ok(p) => p,
            Err(_) => return js_sys::Array::new().into(),
        };
        let prefix = if dir == "/" {
            "/".to_string()
        } else {
            format!("{dir}/")
        };
        let mut names = BTreeSet::new();
        VFS.with(|vfs| {
            for key in vfs.borrow().keys() {
                if let Some(rest) = key.strip_prefix(&prefix) {
                    if let Some(first) = rest.split('/').next() {
                        if !first.is_empty() {
                            names.insert(first.to_string());
                        }
                    }
                }
            }
        });
        VFS_DIRS.with(|dirs| {
            for d in dirs.borrow().iter() {
                if let Some(rest) = d.strip_prefix(&prefix) {
                    if let Some(first) = rest.split('/').next() {
                        if !first.is_empty() {
                            names.insert(first.to_string());
                        }
                    }
                }
            }
        });
        let arr = js_sys::Array::new();
        for name in names {
            arr.push(&JsValue::from_str(&name));
        }
        arr.into()
    }

    /// Check if a path exists in the virtual filesystem (file or directory).
    #[wasm_bindgen(js_name = fileExists)]
    pub fn file_exists(&self, path: &str) -> bool {
        let path = match normalize_path(path) {
            Ok(p) => p,
            Err(_) => return false,
        };
        let in_vfs = VFS.with(|vfs| vfs.borrow().contains_key(&path));
        let in_dirs = VFS_DIRS.with(|dirs| dirs.borrow().contains(&path));
        in_vfs || in_dirs
    }

    /// Create a directory in the virtual filesystem.
    pub fn mkdir(&self, path: &str) {
        let path = match normalize_path(path) {
            Ok(p) => p,
            Err(_) => return,
        };
        vfs_register_directory(&path);
    }

    /// Check if a path is a directory in the virtual filesystem.
    #[wasm_bindgen(js_name = isDirectory)]
    pub fn is_directory(&self, path: &str) -> bool {
        let path = match normalize_path(path) {
            Ok(p) => p,
            Err(_) => return false,
        };
        VFS_DIRS.with(|dirs| dirs.borrow().contains(&path))
    }

    /// Get VFS usage statistics.
    #[wasm_bindgen(js_name = vfsStats)]
    pub fn vfs_stats(&self) -> JsValue {
        let file_count = VFS.with(|vfs| vfs.borrow().len());
        let total_bytes = vfs_total_bytes();
        let json_str = format!(
            "{{\"files\":{},\"bytes\":{},\"maxFiles\":{},\"maxBytes\":{},\"maxFileBytes\":{}}}",
            file_count, total_bytes, VFS_MAX_FILES, VFS_MAX_TOTAL_BYTES, VFS_MAX_FILE_BYTES
        );
        js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
    }

    /// Clear all files and directories from the virtual filesystem.
    #[wasm_bindgen(js_name = resetVFS)]
    pub fn reset_vfs(&self) {
        VFS.with(|vfs| vfs.borrow_mut().clear());
        VFS_DIRS.with(|dirs| {
            let mut set = dirs.borrow_mut();
            set.clear();
            set.insert("/".to_string());
        });
    }

    /// Snapshot the entire VFS as a plain JS object `{ files: {path: content},
    /// dirs: [path] }` — structured-clonable across `postMessage`. Used by the
    /// playground to mirror the worker's VFS back to the main thread after each
    /// eval (and to seed the worker before one). See `loadVfs`.
    #[wasm_bindgen(js_name = dumpVfs)]
    pub fn dump_vfs(&self) -> JsValue {
        let obj = js_sys::Object::new();
        let files = js_sys::Object::new();
        VFS.with(|vfs| {
            for (k, v) in vfs.borrow().iter() {
                let _ = js_sys::Reflect::set(&files, &JsValue::from_str(k), &JsValue::from_str(v));
            }
        });
        let dirs = js_sys::Array::new();
        VFS_DIRS.with(|d| {
            for p in d.borrow().iter() {
                dirs.push(&JsValue::from_str(p));
            }
        });
        let _ = js_sys::Reflect::set(&obj, &JsValue::from_str("files"), &files);
        let _ = js_sys::Reflect::set(&obj, &JsValue::from_str("dirs"), &dirs);
        obj.into()
    }

    /// Replace the entire VFS from a snapshot produced by `dumpVfs`. Resets
    /// only after the complete snapshot passes the same path and quota checks
    /// as ordinary writes. An invalid snapshot leaves the current VFS intact.
    #[wasm_bindgen(js_name = loadVfs)]
    pub fn load_vfs(&self, snapshot: JsValue) {
        if !snapshot.is_object() {
            return;
        }
        let Ok(files) = js_sys::Reflect::get(&snapshot, &JsValue::from_str("files")) else {
            return;
        };
        let Ok(dirs) = js_sys::Reflect::get(&snapshot, &JsValue::from_str("dirs")) else {
            return;
        };
        if !files.is_object() {
            return;
        }
        let Ok(dirs) = dirs.dyn_into::<js_sys::Array>() else {
            return;
        };

        let files_obj: js_sys::Object = files.unchecked_into();
        let mut restored_files = BTreeMap::new();
        let mut total_bytes = 0usize;
        for key in js_sys::Object::keys(&files_obj).iter() {
            let (Some(path), Ok(value)) = (key.as_string(), js_sys::Reflect::get(&files_obj, &key))
            else {
                return;
            };
            let Some(content) = value.as_string() else {
                return;
            };
            let Ok(path) = normalize_path(&path) else {
                return;
            };
            if content.len() > VFS_MAX_FILE_BYTES
                || restored_files.len() >= VFS_MAX_FILES
                || restored_files.contains_key(&path)
            {
                return;
            }
            let Some(next_total) = total_bytes.checked_add(content.len()) else {
                return;
            };
            if next_total > VFS_MAX_TOTAL_BYTES {
                return;
            }
            total_bytes = next_total;
            restored_files.insert(path, content);
        }

        let mut restored_dirs = BTreeSet::new();
        restored_dirs.insert("/".to_string());
        for value in dirs.iter() {
            let Some(path) = value.as_string() else {
                return;
            };
            let Ok(path) = normalize_path(&path) else {
                return;
            };
            let mut current = String::new();
            for segment in path
                .trim_matches('/')
                .split('/')
                .filter(|segment| !segment.is_empty())
            {
                current.push('/');
                current.push_str(segment);
                restored_dirs.insert(current.clone());
            }
        }
        for path in restored_files.keys() {
            let mut current = String::new();
            for segment in path
                .trim_matches('/')
                .split('/')
                .filter(|segment| !segment.is_empty())
            {
                current.push('/');
                current.push_str(segment);
                if current != *path {
                    restored_dirs.insert(current.clone());
                }
            }
        }

        VFS.with(|vfs| *vfs.borrow_mut() = restored_files);
        VFS_DIRS.with(|dirs| *dirs.borrow_mut() = restored_dirs);
    }

    /// Get the Sema version
    pub fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }

    /// Install a sink called with each completed output line as it is produced,
    /// so the Web Worker can stream `println` output to the main thread live
    /// (a long-running / sleeping program shows output as it happens). Pass a
    /// JS function `(line: string) => void`.
    #[wasm_bindgen(js_name = setOutputSink)]
    pub fn set_output_sink(&self, sink: js_sys::Function) {
        OUTPUT_SINK.with(|s| *s.borrow_mut() = Some(sink));
    }
}

impl WasmInterpreter {
    fn eval_success_result(&self, val: &sema_core::Value) -> JsValue {
        eval_result_envelope_with(Ok(val), |val| pretty_print(val, 80))
    }

    fn eval_error_result(&self, e: &sema_core::SemaError) -> JsValue {
        eval_result_envelope_with(Err(e), |val| pretty_print(val, 80))
    }

    fn run_embedded_entry_result(&self, path: &str) -> Result<Value, SemaError> {
        let entry_path = std::path::PathBuf::from(path);
        let bytes = self
            .inner
            .ctx
            .get_embedded_file(&entry_path)
            .ok_or_else(|| SemaError::eval(format!("embedded entry not found: {path}")))?;

        self.inner.ctx.push_file_path(entry_path.clone());
        let result = (|| {
            if sema_vm::is_bytecode_file(&bytes) {
                let compiled = sema_vm::deserialize_from_bytes(&bytes)?;
                sema_eval::execute_compile_result(
                    &self.inner.ctx,
                    self.inner.global_env.clone(),
                    compiled,
                )
            } else {
                let source = String::from_utf8(bytes).map_err(|e| {
                    SemaError::eval(format!("embedded entry is not valid UTF-8: {e}"))
                })?;
                let (exprs, spans) = sema_reader::read_many_with_spans(&source)?;
                self.inner.ctx.merge_span_table(spans.clone());
                sema_eval::eval_module_body_vm(
                    &self.inner.ctx,
                    &self.inner.global_env,
                    &exprs,
                    &spans,
                    Some(entry_path.clone()),
                )
            }
        })();
        self.inner.ctx.pop_file_path();
        result
    }

    fn debug_resume(&self, mode: sema_vm::StepMode) -> JsValue {
        let runtime = self.inner.runtime();
        let root = DEBUG_SESSION.with(|slot| {
            let mut session = slot.borrow_mut();
            let LegacyDebugSlot::Active(sess) = session.as_mut()? else {
                return None;
            };
            if !sess.is_owned_by(&self.inner) {
                return None;
            }
            let root = sess.handle.id();
            if !runtime.is_debug_paused_for(root) {
                return None;
            }
            sess.debug.step_mode = mode;
            if mode != sema_vm::StepMode::Continue {
                // Step depth must be measured against the paused task's own VM
                // (the one that resumes), not any parent parked at the await —
                // so StepOver/StepOut depth comparisons are task-correct.
                if let Some(depth) = runtime.with_paused_root_vm(root, |tvm| tvm.frame_count()) {
                    sess.debug.step_frame_depth = depth;
                }
            }
            Some(root)
        });
        let Some(root) = root else {
            return self.debug_error_str("No paused synchronous debug session");
        };
        // Clear the debug barrier (re-enqueue the paused task) with the step mode
        // now set, then drive to the next stop/settlement.
        if !runtime.debug_resume_root(root) {
            self.debug_stop();
            return self.debug_error_str("The synchronous debugger lost its paused root");
        }
        self.debug_drive()
    }

    fn debug_stopped_result(&self, info: &sema_vm::StopInfo) -> JsValue {
        let output = take_output();
        let output_json = output
            .iter()
            .map(|s| format!("\"{}\"", escape_json(s)))
            .collect::<Vec<_>>()
            .join(",");
        let reason = match info.reason {
            sema_vm::StopReason::Breakpoint => "breakpoint",
            sema_vm::StopReason::Step => "step",
            sema_vm::StopReason::Pause => "pause",
            sema_vm::StopReason::Entry => "entry",
            sema_vm::StopReason::Exception => "exception",
        };
        let json_str = format!(
            "{{\"status\":\"stopped\",\"line\":{},\"reason\":\"{}\",\"output\":[{}]}}",
            info.line, reason, output_json,
        );
        js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
    }

    fn debug_finished_result(&self, val: &sema_core::Value) -> JsValue {
        let output = take_output();
        let val_str = if val.is_nil() {
            "null".to_string()
        } else {
            format!("\"{}\"", escape_json(&sema_core::pretty_print(val, 80)))
        };
        let output_json = output
            .iter()
            .map(|s| format!("\"{}\"", escape_json(s)))
            .collect::<Vec<_>>()
            .join(",");
        let json_str = format!(
            "{{\"status\":\"finished\",\"value\":{},\"output\":[{}],\"error\":null}}",
            val_str, output_json,
        );
        js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
    }

    fn debug_yielded_result(&self) -> JsValue {
        let output = take_output();
        let output_json = output
            .iter()
            .map(|s| format!("\"{}\"", escape_json(s)))
            .collect::<Vec<_>>()
            .join(",");
        let json_str = format!("{{\"status\":\"yielded\",\"output\":[{}]}}", output_json,);
        js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
    }

    fn debug_error_result(&self, e: &sema_core::SemaError) -> JsValue {
        let output = take_output();
        let err_str = e.format_plain();
        let output_json = output
            .iter()
            .map(|s| format!("\"{}\"", escape_json(s)))
            .collect::<Vec<_>>()
            .join(",");
        let json_str = format!(
            "{{\"status\":\"error\",\"output\":[{}],\"error\":\"{}\"}}",
            output_json,
            escape_json(&err_str),
        );
        js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
    }

    fn debug_error_str(&self, msg: &str) -> JsValue {
        let json_str = format!(
            "{{\"status\":\"error\",\"output\":[],\"error\":\"{}\"}}",
            escape_json(msg),
        );
        js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
    }
}

const CALLBACK_HANDLE_KEY: &str = "__semaCallbackHandle";
const JS_MAX_SAFE_INTEGER: i64 = (1_i64 << 53) - 1;

/// JavaScript `Number` cannot exactly represent every Sema integer. Preserve
/// values outside its safe range as JavaScript `BigInt` values.
fn sema_integer_to_jsvalue(decimal: &str, value: i64) -> JsValue {
    if (-JS_MAX_SAFE_INTEGER..=JS_MAX_SAFE_INTEGER).contains(&value) {
        JsValue::from_f64(value as f64)
    } else {
        match js_sys::BigInt::new(&JsValue::from_str(decimal)) {
            Ok(bigint) => bigint.into(),
            Err(_) => JsValue::from_str(decimal),
        }
    }
}

fn callback_handle_from_js(value: &JsValue) -> Option<u32> {
    if !value.is_object() {
        return None;
    }
    let handle = js_sys::Reflect::get(value, &JsValue::from_str(CALLBACK_HANDLE_KEY)).ok()?;
    let n = handle.as_f64()?;
    if n.fract() == 0.0 && n >= 0.0 && n <= u32::MAX as f64 {
        Some(n as u32)
    } else {
        None
    }
}

fn make_callback_handle_object(callback_id: u32) -> JsValue {
    let obj = js_sys::Object::new();
    let _ = js_sys::Reflect::set(
        &obj,
        &JsValue::from_str(CALLBACK_HANDLE_KEY),
        &JsValue::from_f64(callback_id as f64),
    );
    obj.into()
}

fn allocate_callback_handle(
    val: &Value,
    callback_handles: &std::rc::Rc<RefCell<BTreeMap<u32, Value>>>,
    callback_ids_by_value: &std::rc::Rc<RefCell<BTreeMap<u64, u32>>>,
    next_callback_id: &std::rc::Rc<Cell<u32>>,
) -> u32 {
    let raw_bits = val.raw_bits();
    if let Some(existing) = callback_ids_by_value.borrow().get(&raw_bits).copied() {
        return existing;
    }

    let callback_id = next_callback_id.get();
    next_callback_id.set(callback_id.saturating_add(1));
    callback_handles
        .borrow_mut()
        .insert(callback_id, val.clone());
    callback_ids_by_value
        .borrow_mut()
        .insert(raw_bits, callback_id);
    callback_id
}

fn sema_value_to_jsvalue_with_callbacks(
    val: &Value,
    callback_handles: &std::rc::Rc<RefCell<BTreeMap<u32, Value>>>,
    callback_ids_by_value: &std::rc::Rc<RefCell<BTreeMap<u64, u32>>>,
    next_callback_id: &std::rc::Rc<Cell<u32>>,
) -> JsValue {
    match val.view() {
        ValueView::Nil => JsValue::NULL,
        ValueView::Bool(b) => JsValue::from_bool(b),
        ValueView::Int(n) => sema_integer_to_jsvalue(&n.to_string(), n),
        ValueView::BigInt(n) => match js_sys::BigInt::new(&JsValue::from_str(&n.to_string())) {
            Ok(bigint) => bigint.into(),
            Err(_) => JsValue::from_str(&n.to_string()),
        },
        ValueView::Float(f) => JsValue::from_f64(f),
        ValueView::String(s) => JsValue::from_str(&s),
        ValueView::Keyword(s) => JsValue::from_str(&format!(":{}", sema_core::resolve(s))),
        ValueView::Symbol(s) => JsValue::from_str(&sema_core::resolve(s)),
        ValueView::Lambda(_) | ValueView::NativeFn(_) | ValueView::MultiMethod(_) => {
            make_callback_handle_object(allocate_callback_handle(
                val,
                callback_handles,
                callback_ids_by_value,
                next_callback_id,
            ))
        }
        // Bytevectors cross as a Uint8Array so binary payloads (e.g. a bytevector
        // handed to ws/send) reach JS as bytes — not the "#u8(…)" string that the
        // JSON fallback would produce.
        ValueView::Bytevector(bytes) => {
            let arr = js_sys::Uint8Array::new_with_length(bytes.len() as u32);
            arr.copy_from(bytes.as_slice());
            arr.into()
        }
        _ => {
            // For complex types (lists, maps, vectors), go through JSON.
            // Use lossy conversion so NaN/Infinity become null locally
            // instead of stringifying the entire structure.
            let json = sema_core::value_to_json_lossy(val);
            let s = serde_json::to_string(&json).unwrap_or_default();
            js_sys::JSON::parse(&s).unwrap_or(JsValue::NULL)
        }
    }
}

fn js_value_to_sema_value_with_callbacks(
    value: &JsValue,
    callback_handles: &std::rc::Rc<RefCell<BTreeMap<u32, Value>>>,
) -> Result<Value, JsValue> {
    if let Some(callback_id) = callback_handle_from_js(value) {
        return callback_handles
            .borrow()
            .get(&callback_id)
            .cloned()
            .ok_or_else(|| JsValue::from_str(&format!("Unknown callback handle: {callback_id}")));
    }

    if value.is_undefined() || value.is_null() {
        return Ok(Value::nil());
    }

    if let Some(b) = value.as_bool() {
        return Ok(Value::bool(b));
    }

    if let Some(bigint) = value.dyn_ref::<js_sys::BigInt>() {
        let decimal = JsValue::from(
            bigint
                .to_string(10)
                .map_err(|e| JsValue::from_str(&format!("Failed to convert JS BigInt: {e:?}")))?,
        )
        .as_string()
        .ok_or_else(|| JsValue::from_str("Failed to read JS BigInt digits"))?;
        return sema_reader::read(&decimal)
            .map_err(|e| JsValue::from_str(&format!("Failed to parse JS BigInt: {e}")));
    }

    if let Some(n) = value.as_f64() {
        if n.fract() == 0.0 && n >= -(JS_MAX_SAFE_INTEGER as f64) && n <= JS_MAX_SAFE_INTEGER as f64
        {
            return Ok(Value::int(n as i64));
        }
        return Ok(Value::float(n));
    }

    if let Some(s) = value.as_string() {
        return Ok(Value::string(&s));
    }

    // Binary payloads (e.g. a WebSocket binary frame handed to a ws/listen
    // callback) arrive as a Uint8Array or ArrayBuffer. Preserve them as Sema
    // bytevectors — JSON-stringifying a Uint8Array would yield a `{"0":…}`
    // object, silently dropping the binary shape.
    if let Some(arr) = value.dyn_ref::<js_sys::Uint8Array>() {
        return Ok(Value::bytevector(arr.to_vec()));
    }
    if let Some(buf) = value.dyn_ref::<js_sys::ArrayBuffer>() {
        return Ok(Value::bytevector(js_sys::Uint8Array::new(buf).to_vec()));
    }

    let json = js_sys::JSON::stringify(value)
        .map_err(|e| JsValue::from_str(&format!("Failed to serialize JS value: {:?}", e)))?;
    let json_str = json
        .as_string()
        .ok_or_else(|| JsValue::from_str("Failed to convert JS value to JSON string"))?;
    let parsed: serde_json::Value = serde_json::from_str(&json_str)
        .map_err(|e| JsValue::from_str(&format!("Failed to parse JSON value: {e}")))?;
    Ok(sema_core::json_to_value(&parsed))
}

/// Format Sema source code. Returns JSON: {"formatted": "...", "error": null}
/// or {"formatted": null, "error": "..."}
#[wasm_bindgen(js_name = formatCode)]
pub fn format_code(code: &str, width: usize, indent: usize, align: bool) -> JsValue {
    let opts = sema_fmt::FormatOptions {
        width,
        indent,
        align,
        ..Default::default()
    };
    match sema_fmt::format_source(code, &opts) {
        Ok(formatted) => {
            let json_str = format!(
                "{{\"formatted\":\"{}\",\"error\":null}}",
                escape_json(&formatted)
            );
            js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
        }
        Err(e) => {
            let json_str = format!(
                "{{\"formatted\":null,\"error\":\"{}\"}}",
                escape_json(&e.format_plain())
            );
            js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
        }
    }
}

/// The `{value, output, error}` JSON object `evalGlobal`/`evalVM` hand to JS:
/// the pretty-printed value (or `null`), the captured output lines, and the
/// plain-text error (or `null`).
fn eval_result_envelope(result: Result<Value, SemaError>) -> JsValue {
    eval_result_envelope_with(result.as_ref(), |val| pretty_print(val, 80))
}

/// The compatibility `{"value","output","error"}` JSON for one evaluation.
/// Drains the captured output; `show` prints a non-nil value.
fn eval_result_envelope_with(
    result: Result<&Value, &SemaError>,
    show: impl Fn(&Value) -> String,
) -> JsValue {
    let output = take_output();
    let output_json = output
        .iter()
        .map(|s| format!("\"{}\"", escape_json(s)))
        .collect::<Vec<_>>()
        .join(",");
    let json_str = match result {
        Ok(val) => {
            let val_str = if val.is_nil() {
                "null".to_string()
            } else {
                format!("\"{}\"", escape_json(&show(val)))
            };
            format!("{{\"value\":{val_str},\"output\":[{output_json}],\"error\":null}}")
        }
        Err(e) => format!(
            "{{\"value\":null,\"output\":[{output_json}],\"error\":\"{}\"}}",
            escape_json(&e.format_plain())
        ),
    };
    js_sys::JSON::parse(&json_str).unwrap_or(JsValue::NULL)
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // Other C0 control characters must be \uXXXX-escaped; emitting them
            // raw produces invalid JSON that the browser parses as `null`.
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_json_handles_basic_escapes() {
        assert_eq!(escape_json("a\"b\\c\nd\re\tf"), "a\\\"b\\\\c\\nd\\re\\tf");
        assert_eq!(escape_json("plain"), "plain");
    }

    #[test]
    fn escape_json_escapes_c0_control_chars() {
        // WASM-3: control chars < 0x20 (other than \n \r \t) must become
        // \uXXXX escapes, otherwise the emitted JSON is invalid and parses as null.
        assert_eq!(escape_json("\u{0}"), "\\u0000");
        assert_eq!(escape_json("\u{1}\u{1f}"), "\\u0001\\u001f");
        // A bell + backspace + escape char interleaved with text.
        assert_eq!(
            escape_json("x\u{7}y\u{8}z\u{1b}"),
            "x\\u0007y\\u0008z\\u001b"
        );
        // The dedicated escapes are still preferred over the generic form.
        assert_eq!(escape_json("\t"), "\\t");
    }

    #[test]
    fn dead_weak_owner_is_distinct_from_a_live_foreign_owner() {
        let current = Rc::new(());
        let foreign = Rc::new(());
        let foreign_owner = Rc::downgrade(&foreign);
        assert_eq!(
            weak_owner_relation(&foreign_owner, &current),
            OwnerRelation::Foreign
        );

        let dead_owner = {
            let owner = Rc::new(());
            Rc::downgrade(&owner)
        };
        assert_eq!(
            weak_owner_relation(&dead_owner, &current),
            OwnerRelation::Dead
        );
    }

    #[test]
    fn web_archive_metadata_rejects_wrong_build_target() {
        let err = WasmInterpreter::validate_web_archive_metadata(
            Some(env!("CARGO_PKG_VERSION")),
            Some("native"),
            "__main__.semac",
            true,
        )
        .unwrap_err();

        assert!(format!("{}", err.inner()).contains("build target mismatch"));
    }

    #[test]
    fn web_archive_metadata_rejects_version_mismatch() {
        let err = WasmInterpreter::validate_web_archive_metadata(
            Some("0.0.0"),
            Some("web"),
            "__main__.semac",
            true,
        )
        .unwrap_err();

        assert!(format!("{}", err.inner()).contains("archive version mismatch"));
    }

    #[test]
    fn web_archive_metadata_rejects_missing_entry_point() {
        let err = WasmInterpreter::validate_web_archive_metadata(
            Some(env!("CARGO_PKG_VERSION")),
            Some("web"),
            "__main__.semac",
            false,
        )
        .unwrap_err();

        assert!(format!("{}", err.inner()).contains("entry point not found"));
    }

    #[test]
    fn nested_file_parents_are_registered() {
        VFS_DIRS.with(|dirs| {
            let mut dirs = dirs.borrow_mut();
            dirs.clear();
            dirs.insert("/".to_string());
        });

        vfs_register_parent_dirs("/workspace/src/main.sema");

        VFS_DIRS.with(|dirs| {
            let dirs = dirs.borrow();
            assert!(dirs.contains("/workspace"));
            assert!(dirs.contains("/workspace/src"));
            assert!(!dirs.contains("/workspace/src/main.sema"));
        });
    }

    #[test]
    fn normalize_path_rejects_parent_traversal() {
        assert!(normalize_path("/workspace/../secret").is_err());
    }
}
