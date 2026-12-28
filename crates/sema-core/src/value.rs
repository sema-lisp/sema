use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use hashbrown::HashMap as SpurMap;
use lasso::{Key, Rodeo, Spur};
use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::ToPrimitive;

use crate::error::SemaError;
use crate::number::Complex as SemaComplex;
use crate::number::SemaNumber;
use crate::runtime::{NativeCallContext, NativeOutcome, NativeResult};
use crate::EvalContext;

// Compile-time check: NaN-boxing requires 64-bit pointers that fit in 48-bit VA space.
// 32-bit platforms cannot use this representation (pointers don't fit the encoding).
// wasm32 is exempted because its 32-bit pointers always fit in 45 bits.
#[cfg(not(any(target_pointer_width = "64", target_arch = "wasm32")))]
compile_error!("sema-core NaN-boxed Value requires a 64-bit platform (or wasm32)");

// ── String interning ──────────────────────────────────────────────

thread_local! {
    static INTERNER: RefCell<Rodeo> = RefCell::new(Rodeo::default());
}

/// Intern a string in the current thread's table, returning a Spur key.
///
/// The key is valid only on this thread. Transfer the string itself between
/// threads and intern it again on the receiving thread.
pub fn intern(s: &str) -> Spur {
    INTERNER.with(|r| r.borrow_mut().get_or_intern(s))
}

/// Resolve a Spur key from the current thread's interner back to a String.
/// Keys produced on another thread can resolve to unrelated text or panic.
pub fn resolve(spur: Spur) -> String {
    INTERNER.with(|r| r.borrow().resolve(&spur).to_string())
}

// A `Spur` must fit in the 32-bit NaN-box payload below for the packing to round-trip.
const _: () = assert!(std::mem::size_of::<Spur>() == 4);

/// Pack an interned [`Spur`] into the 32 raw bits stored in a NaN-boxed `Value`
/// symbol/keyword payload (inverse of [`bits_to_spur`]).
///
/// The bits are the Spur's underlying `NonZeroU32` value, so two `Value`s holding
/// the same symbol compare equal by raw bits. This and [`bits_to_spur`] are the
/// single place that encodes the Spur↔bits mapping (via lasso's stable [`Key`]
/// API) — both `sema-core` and `sema-vm` go through them instead of `transmute`.
#[inline(always)]
pub fn spur_to_bits(spur: Spur) -> u32 {
    // `Key::into_usize` is offset-by-one (it returns `inner.get() - 1`); the bits
    // we store are the raw `NonZeroU32` value, i.e. `into_usize() + 1`.
    spur.into_usize() as u32 + 1
}

/// Reconstruct a [`Spur`] from the 32 raw bits stored in a NaN-boxed `Value`
/// symbol/keyword payload (inverse of [`spur_to_bits`]).
///
/// `bits` is always a value produced by [`spur_to_bits`] from a real interned
/// key, so it is non-zero and the conversion cannot fail; a zero/invalid `bits`
/// would indicate memory corruption and panics.
#[inline(always)]
pub fn bits_to_spur(bits: u32) -> Spur {
    Spur::try_from_usize((bits - 1) as usize)
        .expect("NaN-boxed symbol/keyword payload is not a valid interned key")
}

/// Resolve a Spur and call f with the &str, avoiding allocation.
pub fn with_resolved<F, R>(spur: Spur, f: F) -> R
where
    F: FnOnce(&str) -> R,
{
    INTERNER.with(|r| {
        let interner = r.borrow();
        f(interner.resolve(&spur))
    })
}

/// Return interner statistics: (count, estimated_memory_bytes).
pub fn interner_stats() -> (usize, usize) {
    INTERNER.with(|r| {
        let interner = r.borrow();
        let count = interner.len();
        let bytes = count * 16; // approximate: Spur (4 bytes) + average string data
        (count, bytes)
    })
}

// ── Gensym counter ────────────────────────────────────────────────

thread_local! {
    static GENSYM_COUNTER: Cell<u64> = const { Cell::new(0) };
}

/// Generate a unique symbol name: `<prefix>__<counter>`.
/// Used by both manual `(gensym)` and auto-gensym `foo#` in quasiquote.
/// Single shared counter prevents collisions between the two mechanisms.
pub fn next_gensym(prefix: &str) -> String {
    GENSYM_COUNTER.with(|c| {
        let val = c.get();
        c.set(val.wrapping_add(1));
        format!("{prefix}__{val}")
    })
}

/// Compare two Spurs by their resolved string content (lexicographic).
pub fn compare_spurs(a: Spur, b: Spur) -> std::cmp::Ordering {
    if a == b {
        return std::cmp::Ordering::Equal;
    }
    INTERNER.with(|r| {
        let interner = r.borrow();
        interner.resolve(&a).cmp(interner.resolve(&b))
    })
}

// ── Supporting types (unchanged public API) ───────────────────────

/// A native function callable from Sema.
pub type NativeFnInner = dyn Fn(&EvalContext, &[Value]) -> Result<Value, SemaError>;
type RuntimeNativeFnInner = dyn for<'a> Fn(&mut NativeCallContext<'a>, &[Value]) -> NativeResult;

/// How a native's runtime ABI can leave the synchronous happy path.
///
/// Consumed by the VM's non-suspending HOF fast path: a callback whose call
/// graph reaches only `Inert` natives (and `CallbackDriven` natives whose
/// callback arguments are themselves provably inert) can run its element loop
/// synchronously, skipping the cooperative drive round-trip per call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeSuspensionClass {
    /// Settles synchronously — returns a value or raises. Every native without
    /// a runtime ABI is inherently inert (its only outcome is `Return`).
    Inert,
    /// Emits `NativeOutcome::Call` for user callbacks taken at these argument
    /// positions and suspends only when one of those callbacks suspends (the
    /// cooperative HOFs: `map`/`filter`/`foldl`/…).
    CallbackDriven(&'static [usize]),
    /// May park the task or issue runtime requests (async/channel/IO offload).
    /// The conservative default for every native with a runtime ABI.
    MaySuspend,
}

pub struct NativeFn {
    pub name: String,
    /// Legacy callback ABI.
    ///
    /// Invariant I2: this boxed callback must not strongly capture a `Value`,
    /// `Env`, or anything that transitively owns either. Traceable state belongs
    /// in a registered `payload`; host infrastructure may capture `Weak` handles.
    pub func: Box<NativeFnInner>,
    pub payload: Option<Rc<dyn Any>>,
    /// Fixed parameter names, in declaration order, for VM-compiled closures
    /// wrapped as native functions. `None` for genuine native functions and
    /// closures whose metadata is unavailable. Rc-shared with the compiled
    /// `Function` so wrapper creation stays allocation-free.
    pub param_names: Option<Rc<[Spur]>>,
    /// True when this `NativeFn` is actually the fallback wrapper for a VM
    /// closure (a user-defined `lambda`/`fn`), not a genuine builtin. The VM
    /// represents closures as `NativeFn`s carrying a `VmClosurePayload`; this
    /// flag lets `type`/`type_name` report `:lambda` instead of `:native-fn`
    /// without sema-core/sema-stdlib needing to know the VM's payload type.
    pub is_closure: bool,
    /// Runtime-aware callback ABI.
    ///
    /// Invariant I2: this boxed callback must not strongly capture a `Value`,
    /// `Env`, or anything that transitively owns either. Traceable state belongs
    /// in a registered `payload`; host infrastructure may capture `Weak` handles.
    runtime_func: Option<Box<RuntimeNativeFnInner>>,
    /// True when this native has ONLY a runtime ABI — its legacy `func` is the
    /// "requires runtime invocation" hard-error stub (async/spawn, channel/*,
    /// async/resolved, …). A dual-ABI native (`simple_with_runtime` /
    /// `with_ctx_runtime`, e.g. `async/sleep`, `__llm-chat-blocking`) has a real
    /// `func` and is NOT runtime-only. Synchronous compatibility entry points
    /// use this to reject only shapes whose value ABI is an error stub; runtime
    /// callback drivers route all callables through `NativeOutcome::Call`.
    runtime_only: bool,
    /// Argument positions whose values the native retains beyond this call.
    /// The VM snapshots closures reachable from only these arguments while the
    /// owning frame is known, avoiding an all-native graph walk. `None` means
    /// the native makes no declaration.
    escaping_args: Option<&'static [usize]>,
    /// Explicit suspension classification, when a registration overrides the
    /// ABI-derived default (see [`NativeFn::suspension_class`]).
    suspension: Option<NativeSuspensionClass>,
}

impl NativeFn {
    /// Constructs a context-free legacy native callback.
    ///
    /// Invariant I2 applies to `f`: do not strongly capture a `Value`, `Env`, or
    /// a transitive owner. Put traceable state in a registered payload; host
    /// infrastructure may capture `Weak` handles.
    pub fn simple(
        name: impl Into<String>,
        f: impl Fn(&[Value]) -> Result<Value, SemaError> + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            func: Box::new(move |_ctx, args| f(args)),
            payload: None,
            param_names: None,
            is_closure: false,
            runtime_func: None,
            runtime_only: false,
            escaping_args: None,
            suspension: None,
        }
    }

    /// Constructs a legacy native callback receiving the evaluator context.
    ///
    /// Invariant I2 applies to `f`: do not strongly capture a `Value`, `Env`, or
    /// a transitive owner. Put traceable state in a registered payload; host
    /// infrastructure may capture `Weak` handles.
    pub fn with_ctx(
        name: impl Into<String>,
        f: impl Fn(&EvalContext, &[Value]) -> Result<Value, SemaError> + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            func: Box::new(f),
            payload: None,
            param_names: None,
            is_closure: false,
            runtime_func: None,
            runtime_only: false,
            escaping_args: None,
            suspension: None,
        }
    }

    /// Constructs a legacy native callback with collector-traceable payload.
    ///
    /// Invariant I2 applies to `f`: do not strongly capture a `Value`, `Env`, or
    /// a transitive owner. Traceable state belongs in `payload`, whose type must
    /// have a registered tracer; host infrastructure may capture `Weak` handles.
    pub fn with_payload(
        name: impl Into<String>,
        payload: Rc<dyn Any>,
        f: impl Fn(&EvalContext, &[Value]) -> Result<Value, SemaError> + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            func: Box::new(f),
            payload: Some(payload),
            param_names: None,
            is_closure: false,
            runtime_func: None,
            runtime_only: false,
            escaping_args: None,
            suspension: None,
        }
    }

    /// Constructs a context-free runtime-aware native callback.
    ///
    /// Invariant I2 applies to `f`: do not strongly capture a `Value`, `Env`, or
    /// a transitive owner. Put traceable state in a registered payload; host
    /// infrastructure may capture `Weak` handles.
    pub fn simple_result(
        name: impl Into<String>,
        f: impl Fn(&[Value]) -> NativeResult + 'static,
    ) -> Self {
        let name = name.into();
        let error_name = name.clone();
        Self {
            name,
            func: Box::new(move |_, _| {
                Err(SemaError::eval(format!(
                    "internal error: runtime native function '{error_name}' requires runtime invocation"
                )))
            }),
            runtime_func: Some(Box::new(move |_, args| f(args))),
            payload: None,
            param_names: None,
            is_closure: false,
            runtime_only: true,
            escaping_args: None,
            suspension: None,
        }
    }

    /// Constructs a runtime-aware callback receiving only its native call
    /// context and arguments. The evaluator context is not passed to `f`.
    ///
    /// Invariant I2 applies to `f`: do not strongly capture a `Value`, `Env`, or
    /// a transitive owner. Put traceable state in a registered payload; host
    /// infrastructure may capture `Weak` handles.
    pub fn with_context_result(
        name: impl Into<String>,
        f: impl for<'a> Fn(&mut NativeCallContext<'a>, &[Value]) -> NativeResult + 'static,
    ) -> Self {
        let name = name.into();
        let error_name = name.clone();
        Self {
            name,
            func: Box::new(move |_, _| {
                Err(SemaError::eval(format!(
                    "internal error: runtime native function '{error_name}' requires runtime invocation"
                )))
            }),
            runtime_func: Some(Box::new(f)),
            payload: None,
            param_names: None,
            is_closure: false,
            runtime_only: true,
            escaping_args: None,
            suspension: None,
        }
    }

    /// Constructs a runtime-aware callback with typed, collector-traceable state.
    ///
    /// The payload type must have a tracer registered with
    /// [`crate::register_payload_tracer`] when it can reach a [`Value`] or
    /// [`crate::Env`]. The payload field owns the sole strong callback-state
    /// edge; the runtime callback captures only a `Weak<T>` and the function
    /// pointer, then temporarily upgrades the weak handle for each invocation.
    pub fn with_payload_result<T: Any + 'static>(
        name: impl Into<String>,
        payload: Rc<T>,
        f: for<'a> fn(&T, &mut NativeCallContext<'a>, &[Value]) -> NativeResult,
    ) -> Self {
        let name = name.into();
        let error_name = name.clone();
        let weak_payload = Rc::downgrade(&payload);
        let payload: Rc<dyn Any> = payload;
        Self {
            name,
            func: Box::new(move |_, _| {
                Err(SemaError::eval(format!(
                    "internal error: runtime native function '{error_name}' requires runtime invocation"
                )))
            }),
            payload: Some(payload),
            param_names: None,
            is_closure: false,
            runtime_func: Some(Box::new(move |context, args| {
                let payload = weak_payload.upgrade().ok_or_else(|| {
                    SemaError::eval("internal error: runtime native payload is unavailable")
                })?;
                f(&payload, context, args)
            })),
            runtime_only: true,
            escaping_args: None,
            suspension: None,
        }
    }

    /// Constructs a dual-ABI native with typed, collector-traceable state.
    ///
    /// The payload type must have a tracer registered with
    /// [`crate::register_payload_tracer`] when it can reach a [`Value`] or
    /// [`crate::Env`]. The payload field owns the sole strong callback-state
    /// edge; both callbacks capture only a `Weak<T>` and their function
    /// pointers, then temporarily upgrade the weak handle for each invocation.
    pub fn with_payload_ctx_runtime<T: Any + 'static>(
        name: impl Into<String>,
        payload: Rc<T>,
        func: fn(&T, &EvalContext, &[Value]) -> Result<Value, SemaError>,
        runtime: for<'a> fn(&T, &mut NativeCallContext<'a>, &[Value]) -> NativeResult,
    ) -> Self {
        let legacy_payload = Rc::downgrade(&payload);
        let runtime_payload = Rc::downgrade(&payload);
        let payload: Rc<dyn Any> = payload;
        Self {
            name: name.into(),
            func: Box::new(move |context, args| {
                let payload = legacy_payload.upgrade().ok_or_else(|| {
                    SemaError::eval("internal error: native payload is unavailable")
                })?;
                func(&payload, context, args)
            }),
            payload: Some(payload),
            param_names: None,
            is_closure: false,
            runtime_func: Some(Box::new(move |context, args| {
                let payload = runtime_payload.upgrade().ok_or_else(|| {
                    SemaError::eval("internal error: runtime native payload is unavailable")
                })?;
                runtime(&payload, context, args)
            })),
            runtime_only: false,
            escaping_args: None,
            suspension: None,
        }
    }

    /// Constructs a native carrying both the synchronous value ABI and the
    /// runtime ABI. The runtime callback runs with an installed
    /// [`TaskContext`](crate::runtime::TaskContext); `func` handles callers that
    /// invoke the native outside a runtime quantum.
    ///
    /// Invariant I2 applies to both callbacks: do not strongly capture a
    /// `Value`, `Env`, or a transitive owner. Put traceable state in a registered
    /// payload; host infrastructure may capture `Weak` handles.
    pub fn simple_with_runtime(
        name: impl Into<String>,
        func: impl Fn(&[Value]) -> Result<Value, SemaError> + 'static,
        runtime: impl for<'a> Fn(&mut NativeCallContext<'a>, &[Value]) -> NativeResult + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            func: Box::new(move |_ctx, args| func(args)),
            runtime_func: Some(Box::new(runtime)),
            payload: None,
            param_names: None,
            is_closure: false,
            runtime_only: false,
            escaping_args: None,
            suspension: None,
        }
    }

    /// Like [`simple_with_runtime`](Self::simple_with_runtime), but the legacy
    /// callback receives the evaluator context (parity with
    /// [`with_ctx`](Self::with_ctx)). The runtime callback drives the native
    /// under the unified cooperative runtime; `func` handles synchronous callers
    /// outside a runtime quantum and therefore only produces plain values.
    ///
    /// Invariant I2 applies to both callbacks: do not strongly capture a
    /// `Value`, `Env`, or a transitive owner. Put traceable state in a registered
    /// payload; host infrastructure may capture `Weak` handles.
    pub fn with_ctx_runtime(
        name: impl Into<String>,
        func: impl Fn(&EvalContext, &[Value]) -> Result<Value, SemaError> + 'static,
        runtime: impl for<'a> Fn(&mut NativeCallContext<'a>, &[Value]) -> NativeResult + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            func: Box::new(func),
            runtime_func: Some(Box::new(runtime)),
            payload: None,
            param_names: None,
            is_closure: false,
            runtime_only: false,
            escaping_args: None,
            suspension: None,
        }
    }

    /// Mark the argument positions whose values this native stores into a
    /// longer-lived object or runtime wait. The metadata is static and carries
    /// no traceable state, preserving invariant I2.
    ///
    /// The declaration also states that the native calls back into Sema only
    /// with values from these positions. An empty slice declares a native that
    /// retains no argument and runs no callback.
    pub fn with_escaping_args(mut self, indices: &'static [usize]) -> Self {
        self.escaping_args = Some(indices);
        self
    }

    /// Argument positions that must be snapshotted before this native runs.
    /// Empty when the native makes no declaration.
    pub fn escaping_args(&self) -> &'static [usize] {
        self.escaping_args.unwrap_or_default()
    }

    /// True when the native declared its escaping arguments, including an empty
    /// declaration. Without one, a legacy value-ABI call must assume that every
    /// argument can reach a callback.
    pub fn declares_escaping_args(&self) -> bool {
        self.escaping_args.is_some()
    }

    /// Mark this native as suspending only through the user callbacks it takes
    /// at `positions` (a cooperative HOF). The metadata is static and carries
    /// no traceable state, preserving invariant I2.
    pub fn with_callback_suspension(mut self, positions: &'static [usize]) -> Self {
        self.suspension = Some(NativeSuspensionClass::CallbackDriven(positions));
        self
    }

    /// This native's suspension classification. Without an explicit override,
    /// derived from the ABI: no runtime ABI means the only possible outcome is
    /// `Return` (inert); any runtime ABI is conservatively `MaySuspend`.
    pub fn suspension_class(&self) -> NativeSuspensionClass {
        self.suspension.unwrap_or(if self.runtime_func.is_none() {
            NativeSuspensionClass::Inert
        } else {
            NativeSuspensionClass::MaySuspend
        })
    }

    #[doc(hidden)]
    /// Invokes the runtime ABI. A legacy callback fallback observes the same
    /// evaluator context carried by the runtime invocation.
    pub fn invoke_runtime(
        &self,
        runtime_context: &mut NativeCallContext<'_>,
        args: &[Value],
    ) -> NativeResult {
        match &self.runtime_func {
            Some(f) => f(runtime_context, args),
            None => (self.func)(runtime_context.eval_context, args).map(NativeOutcome::Return),
        }
    }

    /// True when this native can ONLY run through the runtime ABI — its legacy
    /// value `func` is the "requires runtime invocation" hard-error stub
    /// (`async/spawn`, `channel/*`, `async/resolved`, …). Callback-driving
    /// builtins consult this when they must diagnose an attempted synchronous
    /// invocation. Runtime callback drivers structurally invoke every callable.
    pub fn is_runtime_only(&self) -> bool {
        self.runtime_only
    }
}

impl fmt::Debug for NativeFn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<native-fn {}>", self.name)
    }
}

/// A user-defined lambda.
#[derive(Debug, Clone)]
pub struct Lambda {
    pub params: Vec<Spur>,
    pub rest_param: Option<Spur>,
    pub body: Vec<Value>,
    pub env: Env,
    pub name: Option<Spur>,
}

/// A macro definition.
///
/// A procedural `defmacro` uses `params`/`rest_param`/`body` and leaves
/// `syntax_rules` as `None`. An R7RS `(define-syntax name (syntax-rules ...))`
/// leaves the procedural fields empty and carries its transformer in
/// `syntax_rules`. Both share `TAG_MACRO` so env lookup, display, and GC
/// tracing treat them uniformly.
#[derive(Debug, Clone)]
pub struct Macro {
    pub params: Vec<Spur>,
    pub rest_param: Option<Spur>,
    pub body: Vec<Value>,
    pub name: Spur,
    /// `Some` for a `syntax-rules` transformer; `None` for procedural macros.
    pub syntax_rules: Option<Rc<SyntaxRules>>,
}

/// An R7RS `syntax-rules` transformer: a list of `(pattern template)` rewrite
/// rules, a set of literal identifiers matched by name, and the ellipsis symbol
/// (`...` by default, or a custom one). Patterns and templates are stored as raw
/// quoted `Value` data (list/symbol structure), so they are traced by the GC.
#[derive(Debug, Clone)]
pub struct SyntaxRules {
    pub literals: Vec<Spur>,
    pub ellipsis: Spur,
    /// Each entry is `(pattern, template)`.
    pub rules: Vec<(Value, Value)>,
}

/// A lazy promise: delay/force with memoization.
pub struct Thunk {
    pub body: Value,
    pub forced: RefCell<Option<Value>>,
}

impl fmt::Debug for Thunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.forced.borrow().is_some() {
            write!(f, "<promise (forced)>")
        } else {
            write!(f, "<promise>")
        }
    }
}

impl Clone for Thunk {
    fn clone(&self) -> Self {
        Thunk {
            body: self.body.clone(),
            forced: RefCell::new(self.forced.borrow().clone()),
        }
    }
}

/// State of an async promise/future.
///
/// `Cancelled` is a peer of `Rejected`, not a sub-kind of it: a promise that
/// the user explicitly cancels via `async/cancel` is *not* a normal rejection
/// (which a user might catch and recover from). Keeping the two distinct lets
/// `async/cancelled?` be precise without string-matching, and lets
/// `async/rejected?` honestly report `#f` for cancelled promises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromiseState {
    Pending,
    Resolved(Value),
    Rejected(String),
    Cancelled,
}

/// An async promise: a thin handle to a promise in the unified runtime's
/// `PromiseRegistry`, which is the single source of truth for its state and its
/// settled value. The handle carries only the checked `PromiseId` (Copy,
/// runtime-scoped), so it holds no GC edges — the resolved value lives in the
/// registry (retained there via `Rc`), not on this handle.
#[derive(Clone, Copy)]
pub struct AsyncPromise {
    pub id: crate::runtime::PromiseId,
}

impl fmt::Debug for AsyncPromise {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<async-promise>")
    }
}

/// A bounded async channel for communication between coroutines.
/// A bounded async channel: a thin handle to a channel in the unified runtime's
/// `ChannelRegistry`, which owns the buffer, capacity, closed flag, and the
/// parked sender/receiver queues. The handle carries only the checked
/// `ChannelId` (Copy, runtime-scoped), so it holds no GC edges — the buffered
/// values live in the registry, not on this handle.
#[derive(Clone, Copy)]
pub struct Channel {
    pub id: crate::runtime::ChannelId,
}

impl fmt::Debug for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<channel>")
    }
}

/// A record: tagged product type created by define-record-type.
#[derive(Debug, Clone)]
pub struct Record {
    /// Runtime identity of the declaration that created this value.
    ///
    /// The display tag is not an identity: separate modules and redefinitions
    /// may use the same source name for incompatible records.
    pub type_id: u64,
    pub type_tag: Spur,
    pub field_names: Vec<Spur>,
    pub fields: Vec<Value>,
}

/// Reserved identity for the private record used by `values`.
pub const MULTIPLE_VALUES_RECORD_TYPE_ID: u64 = 0;

static NEXT_RECORD_TYPE_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate a process-unique record declaration identity.
pub fn fresh_record_type_id() -> u64 {
    NEXT_RECORD_TYPE_ID.fetch_add(1, AtomicOrdering::Relaxed)
}

/// A mutable array: an in-place mutable vector of Values (Janet-style
/// `array`). Sharing is by reference — pushing through one handle is visible
/// through every other handle to the same array.
pub struct MutableArray {
    pub items: RefCell<Vec<Value>>,
}

impl fmt::Debug for MutableArray {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Length only: a mutable array can contain itself, so formatting the
        // elements could recurse forever.
        match self.items.try_borrow() {
            Ok(items) => write!(f, "<mutable-array {}>", items.len()),
            Err(_) => write!(f, "<mutable-array (borrowed)>"),
        }
    }
}

impl Clone for MutableArray {
    fn clone(&self) -> Self {
        MutableArray {
            items: RefCell::new(self.items.borrow().clone()),
        }
    }
}

/// A mutable cell: a single in-place mutable Value slot (Janet-style boxed
/// value). Like [`MutableArray`], sharing is by reference.
pub struct MutableCell {
    pub value: RefCell<Value>,
}

impl fmt::Debug for MutableCell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // No contents: a cell can contain itself (directly or through an
        // array), so formatting the inner value could recurse forever.
        write!(f, "<mutable-cell>")
    }
}

impl Clone for MutableCell {
    fn clone(&self) -> Self {
        MutableCell {
            value: RefCell::new(self.value.borrow().clone()),
        }
    }
}

/// A message role in a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Role::System => write!(f, "system"),
            Role::User => write!(f, "user"),
            Role::Assistant => write!(f, "assistant"),
            Role::Tool => write!(f, "tool"),
        }
    }
}

/// A base64-encoded image attachment.
#[derive(Debug, Clone)]
pub struct ImageAttachment {
    pub data: String,
    pub media_type: String,
}

/// A single message in a conversation.
#[derive(Debug, Clone)]
pub struct Message {
    pub role: Role,
    pub content: String,
    /// Optional image attachments (base64-encoded).
    pub images: Vec<ImageAttachment>,
}

/// A prompt: a structured list of messages.
#[derive(Debug, Clone)]
pub struct Prompt {
    pub messages: Vec<Message>,
}

/// A conversation: immutable history + provider config.
#[derive(Debug, Clone)]
pub struct Conversation {
    pub messages: Vec<Message>,
    pub model: String,
    pub metadata: BTreeMap<String, String>,
}

/// A tool definition for LLM function calling.
#[derive(Debug, Clone)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub policy_subjects: Vec<ToolPolicySubject>,
    pub handler: Value,
}

/// Static, inspectable description of the security-relevant subject a tool acts on.
///
/// Argument names refer to the tool's JSON schema. The policy runtime resolves
/// them before invoking the handler and never infers authority from the tool name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolPolicySubject {
    File {
        access: FileAccess,
        path_arg: String,
    },
    NetworkRequest {
        method: Option<String>,
        url_arg: String,
    },
    Command {
        command_arg: String,
    },
    ExternalAction {
        action: String,
        target_arg: Option<String>,
    },
}

/// File-system authority represented by a tool policy subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAccess {
    Read,
    Write,
    Delete,
}

/// Action when an agent response hits the output token limit (`max_tokens`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnMaxTokens {
    /// Return the partial response with `:stop-reason :max-tokens`.
    #[default]
    Return,
    /// Ask the model to continue (up to 3 continuations) and concatenate the text.
    Continue,
    /// Return an LLM error.
    Error,
}

impl OnMaxTokens {
    pub fn parse(value: &str) -> Result<Self, SemaError> {
        match value {
            "return" => Ok(Self::Return),
            "continue" => Ok(Self::Continue),
            "error" => Ok(Self::Error),
            other => Err(SemaError::eval(format!(
                "invalid :on-max-tokens value '{other}' (expected :return, :continue, or :error)"
            ))),
        }
    }

    pub fn from_value(v: &Value) -> Result<Option<Self>, SemaError> {
        if v.is_nil() {
            return Ok(None);
        }
        let name = v
            .as_keyword()
            .or_else(|| v.as_str().map(str::to_string))
            .ok_or_else(|| SemaError::type_error("keyword or string", v.type_name()))?;
        Self::parse(&name).map(Some)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Return => "return",
            Self::Continue => "continue",
            Self::Error => "error",
        }
    }
}

/// Canonical provider prompt-cache setting parsed from `:prompt-cache`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PromptCacheMode {
    /// Do not send explicit prompt-cache breakpoints or routing keys.
    #[default]
    Off,
    /// Enable provider prompt caching with the provider's default TTL (`None`)
    /// or an explicit TTL string (for example `"5m"` or `"1h"`).
    On { ttl: Option<String> },
}

impl PromptCacheMode {
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::On { .. })
    }

    pub fn ttl(&self) -> Option<&str> {
        match self {
            Self::Off => None,
            Self::On { ttl } => ttl.as_deref(),
        }
    }

    pub fn from_value(v: &Value) -> Result<Option<Self>, SemaError> {
        if v.is_nil() {
            return Ok(None);
        }
        if let Some(b) = v.as_bool() {
            return Ok(Some(if b { Self::On { ttl: None } } else { Self::Off }));
        }
        if let Some(map) = v.as_map_rc() {
            if let Some(enabled) = map.get(&Value::keyword("enabled")) {
                if enabled.as_bool() == Some(false) {
                    return Ok(Some(Self::Off));
                }
            }
            let ttl = match map.get(&Value::keyword("ttl")) {
                None => None,
                Some(tv) if tv.is_nil() => None,
                Some(tv) => {
                    let s = tv
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            SemaError::eval(":prompt-cache :ttl must be a non-empty string")
                        })?;
                    Some(s.to_string())
                }
            };
            return Ok(Some(Self::On { ttl }));
        }
        let mode = v
            .as_keyword()
            .or_else(|| v.as_str().map(str::to_string))
            .ok_or_else(|| SemaError::type_error("boolean, keyword, or map", v.type_name()))?;
        match mode.as_str() {
            "off" | "none" | "disabled" => Ok(Some(Self::Off)),
            "auto" | "on" | "enabled" => Ok(Some(Self::On { ttl: None })),
            other => Err(SemaError::eval(format!(
                "invalid :prompt-cache value '{other}' (expected #t, #f, :auto, :none, or {{:ttl \"5m\"|\"1h\"}})"
            ))),
        }
    }
}

/// Parse an Ollama `:keep-alive` option (duration string like `"30m"` or integer
/// seconds like `1800` / `0` / `-1`). `nil` returns `Ok(None)`.
pub fn parse_keep_alive_value(v: &Value) -> Result<Option<serde_json::Value>, SemaError> {
    if v.is_nil() {
        return Ok(None);
    }
    if let Some(s) = v.as_str() {
        if s.trim().is_empty() {
            return Err(SemaError::eval(":keep-alive string must not be empty"));
        }
        return Ok(Some(serde_json::Value::String(s.to_string())));
    }
    if let Some(n) = v.as_int() {
        return Ok(Some(serde_json::json!(n)));
    }
    Err(SemaError::eval(
        ":keep-alive must be a duration string or integer",
    ))
}

/// An agent: system prompt + tools + config for autonomous loops.
#[derive(Debug, Clone)]
pub struct Agent {
    pub name: String,
    pub system: String,
    pub tools: Vec<Value>,
    pub max_turns: usize,
    pub model: String,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub reasoning_effort: Option<String>,
    pub timeout_ms: Option<u64>,
    pub on_max_tokens: Option<OnMaxTokens>,
    /// Per-tool-result byte bound on entry to history. `None` uses the default (50 KiB),
    /// `Some(None)` disables bounding (`nil`), `Some(Some(n))` sets an explicit byte cap.
    pub max_tool_result_bytes: Option<Option<usize>>,
    /// Per-tool-result line bound on entry to history. `None` uses the default (2,000),
    /// `Some(None)` disables bounding (`nil`), `Some(Some(n))` sets an explicit line cap.
    pub max_tool_result_lines: Option<Option<usize>>,
    /// Compaction toggle. `None` auto-enables when the model's context window is known.
    pub compaction: Option<bool>,
    /// Explicit context window override in tokens (useful for custom/local models).
    pub context_window: Option<u32>,
    /// Explicit proactive compaction threshold in tokens.
    pub compact_at: Option<u32>,
    /// Recent token budget preserved verbatim across compaction (default 20,000).
    pub keep_recent_tokens: Option<u32>,
    /// Ollama KV-cache context size (`options.num_ctx`).
    pub num_ctx: Option<u32>,
    /// Provider prompt-caching policy. `None` uses `agent/run`'s default (enabled).
    pub prompt_cache: Option<PromptCacheMode>,
    /// Ollama model retention window (`keep_alive`).
    pub keep_alive: Option<serde_json::Value>,
}

impl Agent {
    /// Build an `Agent` from an evaluated options map. Used by both `defagent`
    /// (`default_name = Some(sym)`) and `(agent opts)` (`default_name = None`).
    pub fn from_options(
        default_name: Option<String>,
        opts: &BTreeMap<Value, Value>,
    ) -> Result<Self, SemaError> {
        let name = default_name.unwrap_or_else(|| {
            opts.get(&Value::keyword("name"))
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default()
        });
        let system = opts
            .get(&Value::keyword("system"))
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let tools = opts
            .get(&Value::keyword("tools"))
            .map(|v| {
                if let Some(l) = v.as_list() {
                    l.to_vec()
                } else if let Some(v) = v.as_vector() {
                    v.to_vec()
                } else {
                    vec![]
                }
            })
            .unwrap_or_default();
        let max_turns = match opts.get(&Value::keyword("max-turns")) {
            None => 10,
            Some(v) if v.is_nil() => 10,
            Some(v) => {
                let n = v
                    .as_int()
                    .ok_or_else(|| SemaError::type_error("integer", v.type_name()))?;
                if n < 0 {
                    return Err(SemaError::eval(":max-turns must be a non-negative integer"));
                }
                n as usize
            }
        };
        let model = opts
            .get(&Value::keyword("model"))
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let max_tokens = match opts.get(&Value::keyword("max-tokens")) {
            None => None,
            Some(v) if v.is_nil() => None,
            Some(v) => {
                let n = v
                    .as_int()
                    .ok_or_else(|| SemaError::type_error("positive integer", v.type_name()))?;
                let positive = u32::try_from(n)
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| SemaError::eval(":max-tokens must be a positive integer"))?;
                Some(positive)
            }
        };
        let temperature = match opts.get(&Value::keyword("temperature")) {
            None => None,
            Some(v) if v.is_nil() => None,
            Some(v) => {
                let t = v
                    .as_float()
                    .ok_or_else(|| SemaError::type_error("number", v.type_name()))?;
                Some(t)
            }
        };
        let reasoning_effort = match opts.get(&Value::keyword("reasoning-effort")) {
            None => None,
            Some(v) if v.is_nil() => None,
            Some(v) => {
                let effort = v
                    .as_keyword()
                    .or_else(|| v.as_str().map(str::to_string))
                    .ok_or_else(|| SemaError::type_error("keyword or string", v.type_name()))?;
                Some(effort)
            }
        };
        let timeout_ms = match opts.get(&Value::keyword("timeout")) {
            None => None,
            Some(v) if v.is_nil() => None,
            Some(v) => {
                let n = v
                    .as_int()
                    .ok_or_else(|| SemaError::type_error("positive integer", v.type_name()))?;
                let positive = u64::try_from(n)
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| SemaError::eval(":timeout must be a positive integer (ms)"))?;
                Some(positive)
            }
        };
        let on_max_tokens = match opts.get(&Value::keyword("on-max-tokens")) {
            None => None,
            Some(v) => OnMaxTokens::from_value(v)?,
        };
        let parse_opt_bound = |key: &str| -> Result<Option<Option<usize>>, SemaError> {
            match opts.get(&Value::keyword(key)) {
                None => Ok(None),
                Some(v) if v.is_nil() => Ok(Some(None)),
                Some(v) => {
                    let n = v
                        .as_int()
                        .ok_or_else(|| SemaError::type_error("positive integer", v.type_name()))?;
                    let positive = usize::try_from(n).ok().filter(|&n| n > 0).ok_or_else(|| {
                        SemaError::eval(format!(":{key} must be a positive integer or nil"))
                    })?;
                    Ok(Some(Some(positive)))
                }
            }
        };
        let parse_opt_u32 = |key: &str| -> Result<Option<u32>, SemaError> {
            match opts.get(&Value::keyword(key)) {
                None => Ok(None),
                Some(v) if v.is_nil() => Ok(None),
                Some(v) => {
                    let n = v
                        .as_int()
                        .ok_or_else(|| SemaError::type_error("positive integer", v.type_name()))?;
                    let positive = u32::try_from(n).ok().filter(|&n| n > 0).ok_or_else(|| {
                        SemaError::eval(format!(":{key} must be a positive integer"))
                    })?;
                    Ok(Some(positive))
                }
            }
        };
        let max_tool_result_bytes = parse_opt_bound("max-tool-result-bytes")?;
        let max_tool_result_lines = parse_opt_bound("max-tool-result-lines")?;
        let compaction = match opts.get(&Value::keyword("compaction")) {
            None => None,
            Some(v) if v.is_nil() => None,
            Some(v) if v.as_bool().is_some() => v.as_bool(),
            Some(v) => {
                let mode = v
                    .as_keyword()
                    .or_else(|| v.as_str().map(str::to_string))
                    .ok_or_else(|| SemaError::type_error("boolean or keyword", v.type_name()))?;
                match mode.as_str() {
                    "none" | "off" | "disabled" => Some(false),
                    "auto" | "on" | "enabled" => Some(true),
                    other => {
                        return Err(SemaError::eval(format!(
                            "invalid :compaction value '{other}' (expected #t, #f, :auto, or :none)"
                        )))
                    }
                }
            }
        };
        let context_window = parse_opt_u32("context-window")?;
        let compact_at = parse_opt_u32("compact-at")?;
        let keep_recent_tokens = parse_opt_u32("keep-recent-tokens")?;
        let num_ctx = parse_opt_u32("num-ctx")?;
        let prompt_cache = match opts.get(&Value::keyword("prompt-cache")) {
            None => None,
            Some(v) => PromptCacheMode::from_value(v)?,
        };
        let keep_alive = match opts.get(&Value::keyword("keep-alive")) {
            None => None,
            Some(v) => parse_keep_alive_value(v)?,
        };

        Ok(Agent {
            name,
            system,
            tools,
            max_turns,
            model,
            max_tokens,
            temperature,
            reasoning_effort,
            timeout_ms,
            on_max_tokens,
            max_tool_result_bytes,
            max_tool_result_lines,
            compaction,
            context_window,
            compact_at,
            keep_recent_tokens,
            num_ctx,
            prompt_cache,
            keep_alive,
        })
    }
}

/// A multimethod: dispatch-function + method table.
/// Interior-mutable so `defmethod` can add methods after creation.
pub struct MultiMethod {
    pub name: Spur,
    pub dispatch_fn: Value,
    pub methods: RefCell<BTreeMap<Value, Value>>,
    pub default: RefCell<Option<Value>>,
}

impl fmt::Debug for MultiMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<multimethod {}>", resolve(self.name))
    }
}

/// Invoke a multimethod's dispatch function synchronously and select its
/// handler. This is the host-only value-ABI path used outside an active runtime
/// quantum. Runtime callers structurally invoke the dispatch function and then
/// use [`select_multimethod_handler`] with its returned dispatch value.
pub fn resolve_multimethod_handler(
    ctx: &EvalContext,
    mm: &MultiMethod,
    args: &[Value],
) -> Result<Value, SemaError> {
    let dispatch_val = crate::call_callback(ctx, &mm.dispatch_fn, args)?;
    select_multimethod_handler(mm, &dispatch_val)
}

/// Select the handler for an already-computed multimethod dispatch value.
/// Performs no evaluator callback and is therefore safe inside runtime
/// continuations.
pub fn select_multimethod_handler(
    mm: &MultiMethod,
    dispatch_val: &Value,
) -> Result<Value, SemaError> {
    let methods = mm.methods.borrow();
    if let Some(handler) = methods.get(dispatch_val) {
        Ok(handler.clone())
    } else {
        drop(methods);
        let default = mm.default.borrow().clone();
        default.ok_or_else(|| {
            SemaError::eval(format!(
                "no method in multimethod '{}' for dispatch value: {}",
                resolve(mm.name),
                dispatch_val
            ))
            .with_hint("add a (defmethod name :default handler) to handle unmatched values")
        })
    }
}

/// Trait for stream implementations (files, buffers, serial ports, etc.).
/// All methods take `&self` — interior mutability is handled by the implementation.
pub trait SemaStream: fmt::Debug {
    fn read(&self, buf: &mut [u8]) -> Result<usize, SemaError>;
    fn write(&self, data: &[u8]) -> Result<usize, SemaError>;
    fn available(&self) -> Result<bool, SemaError> {
        Ok(false)
    }
    fn flush(&self) -> Result<(), SemaError> {
        Ok(())
    }
    fn close(&self) -> Result<(), SemaError> {
        Ok(())
    }
    fn is_readable(&self) -> bool {
        true
    }
    fn is_writable(&self) -> bool {
        true
    }
    fn stream_type(&self) -> &'static str;
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Sized wrapper around `dyn SemaStream` for NaN-boxing (thin pointer via Rc<StreamBox>).
/// Tracks closed state centrally so all impls get close-guarding for free.
pub struct StreamBox {
    inner: RefCell<Box<dyn SemaStream>>,
    closed: Cell<bool>,
}

impl StreamBox {
    pub fn new(s: impl SemaStream + 'static) -> Self {
        StreamBox {
            inner: RefCell::new(Box::new(s)),
            closed: Cell::new(false),
        }
    }

    pub fn read(&self, buf: &mut [u8]) -> Result<usize, SemaError> {
        if self.closed.get() {
            return Err(SemaError::eval("stream/read: stream is closed"));
        }
        self.inner.borrow().read(buf)
    }

    pub fn write(&self, data: &[u8]) -> Result<usize, SemaError> {
        if self.closed.get() {
            return Err(SemaError::eval("stream/write: stream is closed"));
        }
        self.inner.borrow().write(data)
    }

    pub fn flush(&self) -> Result<(), SemaError> {
        if self.closed.get() {
            return Err(SemaError::eval("stream/flush: stream is closed"));
        }
        self.inner.borrow().flush()
    }

    pub fn close(&self) -> Result<(), SemaError> {
        if self.closed.get() {
            return Ok(()); // double-close is a no-op
        }
        self.inner.borrow().close()?;
        self.closed.set(true);
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.closed.get()
    }

    pub fn is_readable(&self) -> bool {
        !self.closed.get() && self.inner.borrow().is_readable()
    }

    pub fn is_writable(&self) -> bool {
        !self.closed.get() && self.inner.borrow().is_writable()
    }

    pub fn available(&self) -> Result<bool, SemaError> {
        if self.closed.get() {
            return Ok(false);
        }
        self.inner.borrow().available()
    }

    pub fn stream_type(&self) -> &'static str {
        self.inner.borrow().stream_type()
    }

    pub fn borrow_inner(&self) -> std::cell::Ref<'_, Box<dyn SemaStream>> {
        self.inner.borrow()
    }
}

impl fmt::Debug for StreamBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<stream:{}>", self.stream_type())
    }
}

impl Clone for MultiMethod {
    fn clone(&self) -> Self {
        MultiMethod {
            name: self.name,
            dispatch_fn: self.dispatch_fn.clone(),
            methods: RefCell::new(self.methods.borrow().clone()),
            default: RefCell::new(self.default.borrow().clone()),
        }
    }
}

// ── NaN-boxing constants ──────────────────────────────────────────

// IEEE 754 double layout:
//   bit 63:     sign
//   bits 62-52: exponent (11 bits)
//   bits 51-0:  mantissa (52 bits), bit 51 = quiet NaN bit
//
// Boxed (non-float) values use: sign=1, exp=all 1s, quiet=1
//   Then bits 50-45 = TAG (6 bits), bits 44-0 = PAYLOAD (45 bits)

/// Mask for checking if a value is boxed (sign + exponent + quiet bit)
const BOX_MASK: u64 = 0xFFF8_0000_0000_0000;

/// The 45-bit payload mask
const PAYLOAD_MASK: u64 = (1u64 << 45) - 1; // 0x1FFF_FFFF_FFFF

/// Sign-extension bit for 45-bit signed integers
const INT_SIGN_BIT: u64 = 1u64 << 44;

/// 6-bit mask for extracting the tag from a boxed value (bits 50-45).
const TAG_MASK_6BIT: u64 = 0x3F;

/// Canonical quiet NaN (sign=0) — used for NaN float values to avoid collision with boxed
const CANONICAL_NAN: u64 = 0x7FF8_0000_0000_0000;

// Tags (6 bits, encoded in bits 50-45)
const TAG_NIL: u64 = 0;
const TAG_FALSE: u64 = 1;
const TAG_TRUE: u64 = 2;
const TAG_INT_SMALL: u64 = 3;
const TAG_CHAR: u64 = 4;
const TAG_SYMBOL: u64 = 5;
const TAG_KEYWORD: u64 = 6;
const TAG_INT_BIG: u64 = 7;
const TAG_STRING: u64 = 8;
const TAG_LIST: u64 = 9;
const TAG_VECTOR: u64 = 10;
const TAG_MAP: u64 = 11;
const TAG_HASHMAP: u64 = 12;
const TAG_LAMBDA: u64 = 13;
const TAG_MACRO: u64 = 14;
pub const TAG_NATIVE_FN: u64 = 15;
const TAG_PROMPT: u64 = 16;
const TAG_MESSAGE: u64 = 17;
const TAG_CONVERSATION: u64 = 18;
const TAG_TOOL_DEF: u64 = 19;
const TAG_AGENT: u64 = 20;
const TAG_THUNK: u64 = 21;
const TAG_RECORD: u64 = 22;
const TAG_BYTEVECTOR: u64 = 23;
const TAG_MULTIMETHOD: u64 = 24;
const TAG_STREAM: u64 = 25;
const TAG_F64_ARRAY: u64 = 26;
const TAG_I64_ARRAY: u64 = 27;
const TAG_ASYNC_PROMISE: u64 = 28;
const TAG_CHANNEL: u64 = 29;
const TAG_BIGINT: u64 = 30;
const TAG_RATIONAL: u64 = 31;
const TAG_COMPLEX: u64 = 32;
const TAG_MUTABLE_ARRAY: u64 = 33;
const TAG_MUTABLE_CELL: u64 = 34;

/// Small-int range: [-2^44, 2^44 - 1] = [-17_592_186_044_416, +17_592_186_044_415]
const SMALL_INT_MIN: i64 = -(1i64 << 44);
const SMALL_INT_MAX: i64 = (1i64 << 44) - 1;

// ── Public NaN-boxing constants for VM use ────────────────────────

/// Tag + box combined mask: upper 19 bits (sign + exponent + quiet + 6-bit tag).
pub const NAN_TAG_MASK: u64 = BOX_MASK | (TAG_MASK_6BIT << 45); // 0xFFFF_E000_0000_0000

/// The expected upper bits for a small int value: BOX_MASK | (TAG_INT_SMALL << 45).
pub const NAN_INT_SMALL_PATTERN: u64 = BOX_MASK | (TAG_INT_SMALL << 45);

/// Public payload mask (45 bits).
pub const NAN_PAYLOAD_MASK: u64 = PAYLOAD_MASK;

/// Sign bit within the 45-bit payload (bit 44) — for sign-extending small ints.
pub const NAN_INT_SIGN_BIT: u64 = INT_SIGN_BIT;

/// Number of payload bits in NaN-boxed values (45).
pub const NAN_PAYLOAD_BITS: u32 = 45;

// ── Helpers for encoding/decoding ─────────────────────────────────

#[inline(always)]
fn make_boxed(tag: u64, payload: u64) -> u64 {
    BOX_MASK | (tag << 45) | (payload & PAYLOAD_MASK)
}

#[inline(always)]
fn is_boxed(bits: u64) -> bool {
    (bits & BOX_MASK) == BOX_MASK
}

#[inline(always)]
fn get_tag(bits: u64) -> u64 {
    (bits >> 45) & TAG_MASK_6BIT
}

#[inline(always)]
fn get_payload(bits: u64) -> u64 {
    bits & PAYLOAD_MASK
}

#[inline(always)]
fn ptr_to_payload(ptr: *const u8) -> u64 {
    let raw = ptr as u64;
    debug_assert!(raw & 0x7 == 0, "pointer not 8-byte aligned: 0x{:x}", raw);
    debug_assert!(
        raw >> 48 == 0,
        "pointer exceeds 48-bit VA space: 0x{:x}",
        raw
    );
    raw >> 3
}

#[inline(always)]
fn payload_to_ptr(payload: u64) -> *const u8 {
    (payload << 3) as *const u8
}

// ── ValueView: pattern-matching enum ──────────────────────────────

/// A view of a NaN-boxed Value for pattern matching.
/// Returned by `Value::view()`. Heap types hold Rc (refcount bumped).
pub enum ValueView {
    Nil,
    Bool(bool),
    Int(i64),
    BigInt(Rc<BigInt>),
    Rational(Rc<BigRational>),
    Complex(Rc<SemaComplex>),
    Float(f64),
    String(Rc<String>),
    Symbol(Spur),
    Keyword(Spur),
    Char(char),
    List(Rc<Vec<Value>>),
    Vector(Rc<Vec<Value>>),
    Map(Rc<BTreeMap<Value, Value>>),
    HashMap(Rc<hashbrown::HashMap<Value, Value>>),
    Lambda(Rc<Lambda>),
    Macro(Rc<Macro>),
    NativeFn(Rc<NativeFn>),
    Prompt(Rc<Prompt>),
    Message(Rc<Message>),
    Conversation(Rc<Conversation>),
    ToolDef(Rc<ToolDefinition>),
    Agent(Rc<Agent>),
    Thunk(Rc<Thunk>),
    Record(Rc<Record>),
    Bytevector(Rc<Vec<u8>>),
    MultiMethod(Rc<MultiMethod>),
    Stream(Rc<StreamBox>),
    F64Array(Rc<Vec<f64>>),
    I64Array(Rc<Vec<i64>>),
    AsyncPromise(Rc<AsyncPromise>),
    Channel(Rc<Channel>),
    MutableArray(Rc<MutableArray>),
    MutableCell(Rc<MutableCell>),
}

/// A borrowing view of a `Value` — like `ValueView` but returns references
/// instead of cloning `Rc`s, avoiding refcount mutations on every comparison,
/// hash, and ordering operation.
pub enum ValueViewRef<'a> {
    Nil,
    Bool(bool),
    Int(i64),
    BigInt(&'a BigInt),
    Rational(&'a BigRational),
    Complex(&'a SemaComplex),
    Float(f64),
    String(&'a str),
    Symbol(Spur),
    Keyword(Spur),
    Char(char),
    List(&'a [Value]),
    Vector(&'a [Value]),
    Map(&'a BTreeMap<Value, Value>),
    HashMap(&'a hashbrown::HashMap<Value, Value>),
    Lambda(&'a Lambda),
    Macro(&'a Macro),
    NativeFn(&'a NativeFn),
    Prompt(&'a Prompt),
    Message(&'a Message),
    Conversation(&'a Conversation),
    ToolDef(&'a ToolDefinition),
    Agent(&'a Agent),
    Thunk(&'a Thunk),
    Record(&'a Record),
    Bytevector(&'a [u8]),
    MultiMethod(&'a MultiMethod),
    Stream(&'a StreamBox),
    F64Array(&'a [f64]),
    I64Array(&'a [i64]),
    AsyncPromise(&'a AsyncPromise),
    Channel(&'a Channel),
    MutableArray(&'a MutableArray),
    MutableCell(&'a MutableCell),
}

// ── The NaN-boxed Value type ──────────────────────────────────────

/// The core Value type for all Sema data.
/// NaN-boxed: stored as 8 bytes. Floats stored directly,
/// everything else encoded in quiet-NaN payload space.
///
/// A value is neither `Send` nor `Sync`: symbols and keywords are keys into
/// the creating thread's string interner, and heap values use non-atomic
/// reference counts. This applies to every value, including integers and
/// booleans. Transfer owned Rust data such as strings or JSON between threads,
/// then construct values on the receiving thread.
///
/// ```compile_fail
/// use sema_core::Value;
/// let value = Value::keyword("status");
/// std::thread::spawn(move || println!("{value}"));
/// ```
#[repr(transparent)]
pub struct Value(u64, PhantomData<Rc<()>>);

// ── Constructors ──────────────────────────────────────────────────

impl Value {
    // -- Immediate constructors --

    pub const NIL: Value = Value(make_boxed_const(TAG_NIL, 0), PhantomData);
    pub const TRUE: Value = Value(make_boxed_const(TAG_TRUE, 0), PhantomData);
    pub const FALSE: Value = Value(make_boxed_const(TAG_FALSE, 0), PhantomData);

    #[inline(always)]
    pub fn nil() -> Value {
        Value::NIL
    }

    #[inline(always)]
    pub fn bool(b: bool) -> Value {
        if b {
            Value::TRUE
        } else {
            Value::FALSE
        }
    }

    #[inline(always)]
    pub fn int(n: i64) -> Value {
        if (SMALL_INT_MIN..=SMALL_INT_MAX).contains(&n) {
            // Encode as small int (45-bit two's complement)
            let payload = (n as u64) & PAYLOAD_MASK;
            Value(make_boxed(TAG_INT_SMALL, payload), PhantomData)
        } else {
            // Out of range: heap-allocate (through the boxing funnel so the
            // uniform-header guards in `from_rc_ptr` apply here too)
            Value::from_rc_ptr(TAG_INT_BIG, Rc::new(n))
        }
    }

    #[inline(always)]
    pub fn float(f: f64) -> Value {
        let bits = f.to_bits();
        if f.is_nan() {
            // Canonicalize NaN to avoid collision with boxed patterns
            Value(CANONICAL_NAN, PhantomData)
        } else {
            // Check: a non-NaN float could still have the BOX_MASK pattern
            // This happens for negative infinity and some subnormals — but
            // negative infinity is 0xFFF0_0000_0000_0000 which does NOT match
            // BOX_MASK (0xFFF8...) because bit 51 (quiet) is 0.
            // In IEEE 754, the only values with all exponent bits set AND quiet bit set
            // are quiet NaNs, which we've already canonicalized above.
            debug_assert!(
                !is_boxed(bits),
                "non-NaN float collides with boxed pattern: {:?} = 0x{:016x}",
                f,
                bits
            );
            Value(bits, PhantomData)
        }
    }

    #[inline(always)]
    pub fn char(c: char) -> Value {
        Value(make_boxed(TAG_CHAR, c as u64), PhantomData)
    }

    /// Construct a symbol from a key interned on the current thread.
    #[inline(always)]
    pub fn symbol_from_spur(spur: Spur) -> Value {
        Value(
            make_boxed(TAG_SYMBOL, spur_to_bits(spur) as u64),
            PhantomData,
        )
    }

    /// Intern `s` and construct a symbol on the current thread.
    pub fn symbol(s: &str) -> Value {
        Value::symbol_from_spur(intern(s))
    }

    /// Construct a keyword from a key interned on the current thread.
    #[inline(always)]
    pub fn keyword_from_spur(spur: Spur) -> Value {
        Value(
            make_boxed(TAG_KEYWORD, spur_to_bits(spur) as u64),
            PhantomData,
        )
    }

    /// Intern `s` and construct a keyword on the current thread.
    pub fn keyword(s: &str) -> Value {
        Value::keyword_from_spur(intern(s))
    }

    // -- Heap constructors --

    fn from_rc_ptr<T>(tag: u64, rc: Rc<T>) -> Value {
        // Compile-time guard for the uniform clone/drop fast path: a payload
        // whose alignment exceeded the RcBox header would sit at a different
        // offset, and the tag-free header read would corrupt the refcount.
        // Enforced per-instantiation, so every future heap payload type is
        // covered automatically (see RC_HEADER).
        const { assert!(std::mem::align_of::<T>() <= RC_HEADER) };
        #[cfg(debug_assertions)]
        let count = Rc::strong_count(&rc);
        let ptr = Rc::into_raw(rc) as *const u8;
        // Validate the header offset on every boxing in debug builds: the
        // strong count read through the uniform offset must agree with `Rc`.
        #[cfg(debug_assertions)]
        unsafe {
            debug_assert_eq!(
                rc_strong_cell(ptr).get(),
                count,
                "RcBox header offset mismatch for {}",
                std::any::type_name::<T>()
            );
        }
        Value(make_boxed(tag, ptr_to_payload(ptr)), PhantomData)
    }

    /// Construct an integer of any magnitude, normalizing to the tightest
    /// representation: values in i64 range become a fixnum/int-big, larger
    /// values are heap-boxed under `TAG_BIGINT`.
    pub fn from_bigint(n: BigInt) -> Value {
        match n.to_i64() {
            Some(i) => Value::int(i),
            None => Value::from_rc_ptr(TAG_BIGINT, Rc::new(n)),
        }
    }

    /// Construct an exact rational, normalizing integer-valued rationals
    /// (e.g. `6/3`) down to the tightest integer representation.
    pub fn rational(r: BigRational) -> Value {
        if r.is_integer() {
            Value::from_bigint(r.to_integer())
        } else {
            Value::from_rc_ptr(TAG_RATIONAL, Rc::new(r))
        }
    }

    /// Construct a complex number from its real/imaginary tower components,
    /// normalizing an exact-zero imaginary part down to the real part alone.
    pub fn complex(re: SemaNumber, im: SemaNumber) -> Value {
        Value::from_number(SemaNumber::Complex(Box::new(SemaComplex { re, im })))
    }

    pub fn string(s: &str) -> Value {
        Value::from_rc_ptr(TAG_STRING, Rc::new(s.to_string()))
    }

    /// Construct a string value from an already-owned `String` without the
    /// extra copy `Value::string(&s)` would make. Prefer this whenever the
    /// caller has just built the `String` and won't use it again.
    pub fn string_owned(s: String) -> Value {
        Value::from_rc_ptr(TAG_STRING, Rc::new(s))
    }

    pub fn string_from_rc(rc: Rc<String>) -> Value {
        Value::from_rc_ptr(TAG_STRING, rc)
    }

    pub fn list(v: Vec<Value>) -> Value {
        Value::from_rc_ptr(TAG_LIST, Rc::new(v))
    }

    pub fn list_from_rc(rc: Rc<Vec<Value>>) -> Value {
        Value::from_rc_ptr(TAG_LIST, rc)
    }

    pub fn vector(v: Vec<Value>) -> Value {
        Value::from_rc_ptr(TAG_VECTOR, Rc::new(v))
    }

    pub fn vector_from_rc(rc: Rc<Vec<Value>>) -> Value {
        Value::from_rc_ptr(TAG_VECTOR, rc)
    }

    pub fn map(m: BTreeMap<Value, Value>) -> Value {
        Value::from_rc_ptr(TAG_MAP, Rc::new(m))
    }

    pub fn map_from_rc(rc: Rc<BTreeMap<Value, Value>>) -> Value {
        Value::from_rc_ptr(TAG_MAP, rc)
    }

    pub fn hashmap(entries: Vec<(Value, Value)>) -> Value {
        let map: hashbrown::HashMap<Value, Value> = entries.into_iter().collect();
        Value::from_rc_ptr(TAG_HASHMAP, Rc::new(map))
    }

    pub fn hashmap_from_rc(rc: Rc<hashbrown::HashMap<Value, Value>>) -> Value {
        Value::from_rc_ptr(TAG_HASHMAP, rc)
    }

    pub fn lambda(l: Lambda) -> Value {
        Value::from_rc_ptr(TAG_LAMBDA, Rc::new(l))
    }

    pub fn lambda_from_rc(rc: Rc<Lambda>) -> Value {
        Value::from_rc_ptr(TAG_LAMBDA, rc)
    }

    pub fn macro_val(m: Macro) -> Value {
        Value::from_rc_ptr(TAG_MACRO, Rc::new(m))
    }

    pub fn macro_from_rc(rc: Rc<Macro>) -> Value {
        Value::from_rc_ptr(TAG_MACRO, rc)
    }

    pub fn native_fn(f: NativeFn) -> Value {
        Value::from_rc_ptr(TAG_NATIVE_FN, Rc::new(f))
    }

    pub fn native_fn_from_rc(rc: Rc<NativeFn>) -> Value {
        Value::from_rc_ptr(TAG_NATIVE_FN, rc)
    }

    pub fn prompt(p: Prompt) -> Value {
        Value::from_rc_ptr(TAG_PROMPT, Rc::new(p))
    }

    pub fn prompt_from_rc(rc: Rc<Prompt>) -> Value {
        Value::from_rc_ptr(TAG_PROMPT, rc)
    }

    pub fn message(m: Message) -> Value {
        Value::from_rc_ptr(TAG_MESSAGE, Rc::new(m))
    }

    pub fn message_from_rc(rc: Rc<Message>) -> Value {
        Value::from_rc_ptr(TAG_MESSAGE, rc)
    }

    pub fn conversation(c: Conversation) -> Value {
        Value::from_rc_ptr(TAG_CONVERSATION, Rc::new(c))
    }

    pub fn conversation_from_rc(rc: Rc<Conversation>) -> Value {
        Value::from_rc_ptr(TAG_CONVERSATION, rc)
    }

    pub fn tool_def(t: ToolDefinition) -> Value {
        Value::from_rc_ptr(TAG_TOOL_DEF, Rc::new(t))
    }

    pub fn tool_def_from_rc(rc: Rc<ToolDefinition>) -> Value {
        Value::from_rc_ptr(TAG_TOOL_DEF, rc)
    }

    pub fn agent(a: Agent) -> Value {
        Value::from_rc_ptr(TAG_AGENT, Rc::new(a))
    }

    pub fn agent_from_rc(rc: Rc<Agent>) -> Value {
        Value::from_rc_ptr(TAG_AGENT, rc)
    }

    pub fn thunk(t: Thunk) -> Value {
        let rc = Rc::new(t);
        // Cold data-cycle constructor (CORE-2, plan §5.2): a thunk can carry a
        // closure-free cycle through its `forced` cell, so every fresh thunk
        // is a collector candidate. `from_rc` wrappers are exempt — they wrap
        // allocations registered at their own creation site.
        crate::cycle::register_candidate(crate::cycle::GcNode::Thunk(Rc::downgrade(&rc)));
        Value::from_rc_ptr(TAG_THUNK, rc)
    }

    pub fn thunk_from_rc(rc: Rc<Thunk>) -> Value {
        Value::from_rc_ptr(TAG_THUNK, rc)
    }

    pub fn record(r: Record) -> Value {
        Value::from_rc_ptr(TAG_RECORD, Rc::new(r))
    }

    pub fn record_from_rc(rc: Rc<Record>) -> Value {
        Value::from_rc_ptr(TAG_RECORD, rc)
    }

    pub fn bytevector(bytes: Vec<u8>) -> Value {
        Value::from_rc_ptr(TAG_BYTEVECTOR, Rc::new(bytes))
    }

    pub fn bytevector_from_rc(rc: Rc<Vec<u8>>) -> Value {
        Value::from_rc_ptr(TAG_BYTEVECTOR, rc)
    }

    pub fn f64_array(data: Vec<f64>) -> Value {
        Value::from_rc_ptr(TAG_F64_ARRAY, Rc::new(data))
    }

    pub fn f64_array_from_rc(rc: Rc<Vec<f64>>) -> Value {
        Value::from_rc_ptr(TAG_F64_ARRAY, rc)
    }

    pub fn i64_array(data: Vec<i64>) -> Value {
        Value::from_rc_ptr(TAG_I64_ARRAY, Rc::new(data))
    }

    pub fn i64_array_from_rc(rc: Rc<Vec<i64>>) -> Value {
        Value::from_rc_ptr(TAG_I64_ARRAY, rc)
    }

    pub fn multimethod(m: MultiMethod) -> Value {
        let rc = Rc::new(m);
        // Cold data-cycle constructor (CORE-2): the method table / default
        // cells can close a closure-free cycle (e.g. a method value that is
        // the multimethod itself).
        crate::cycle::register_candidate(crate::cycle::GcNode::MultiMethod(Rc::downgrade(&rc)));
        Value::from_rc_ptr(TAG_MULTIMETHOD, rc)
    }

    pub fn multimethod_from_rc(rc: Rc<MultiMethod>) -> Value {
        Value::from_rc_ptr(TAG_MULTIMETHOD, rc)
    }

    pub fn stream(s: impl SemaStream + 'static) -> Value {
        Value::from_rc_ptr(TAG_STREAM, Rc::new(StreamBox::new(s)))
    }

    pub fn stream_from_rc(rc: Rc<StreamBox>) -> Value {
        Value::from_rc_ptr(TAG_STREAM, rc)
    }

    pub fn async_promise(promise: AsyncPromise) -> Value {
        // Cold data-cycle constructor (CORE-2): the handle carries only a
        // `PromiseId`, but the promise's SETTLED value lives in the runtime's
        // `PromiseRegistry` and can reach back to this handle (a promise that
        // resolves to a structure holding the promise). Register the handle as a
        // candidate — carrying the id so a dead-handle prune can also evict the
        // registry record — so the collector traces that interior (via the
        // runtime interior hooks) and severs the cycle. No hook = no interior
        // edge (leaf), which is safe.
        let rc = Rc::new(promise);
        crate::cycle::register_candidate(crate::cycle::GcNode::Promise {
            weak: Rc::downgrade(&rc),
            id: rc.id,
        });
        Value::from_rc_ptr(TAG_ASYNC_PROMISE, rc)
    }
    /// Build a promise `Value` from a runtime `PromiseId`. The registry owns the
    /// promise's state; this is just the language-facing handle to it.
    pub fn async_promise_id(id: crate::runtime::PromiseId) -> Value {
        Value::async_promise(AsyncPromise { id })
    }
    /// Rebuild a promise handle `Value` from an existing `Rc` WITHOUT re-registering
    /// a GC candidate — used by the collector to upgrade a candidate `Weak` into a
    /// snapshot handle for the duration of a pass.
    pub fn async_promise_from_rc(rc: Rc<AsyncPromise>) -> Value {
        Value::from_rc_ptr(TAG_ASYNC_PROMISE, rc)
    }
    pub fn channel(ch: Channel) -> Value {
        // Cold data-cycle constructor (CORE-2): the handle carries only a
        // `ChannelId`, but the channel's BUFFER lives in the runtime's
        // `ChannelRegistry` and can hold values that reach back to this handle
        // (a channel that buffers itself, or a closure captured into its
        // buffer). Register the handle as a candidate — carrying the id so a
        // dead-handle prune can also evict the registry record — so the
        // collector traces the buffer (via the runtime interior hooks) and
        // severs the cycle. No hook = no interior edge (leaf), which is safe.
        let rc = Rc::new(ch);
        crate::cycle::register_candidate(crate::cycle::GcNode::Channel {
            weak: Rc::downgrade(&rc),
            id: rc.id,
        });
        Value::from_rc_ptr(TAG_CHANNEL, rc)
    }
    /// Build a channel `Value` from a runtime `ChannelId`. The registry owns the
    /// channel's buffer/state; this is just the language-facing handle to it.
    pub fn channel_id(id: crate::runtime::ChannelId) -> Value {
        Value::channel(Channel { id })
    }
    /// Rebuild a channel handle `Value` from an existing `Rc` WITHOUT re-registering
    /// a GC candidate — used by the collector to upgrade a candidate `Weak` into a
    /// snapshot handle for the duration of a pass.
    pub fn channel_from_rc(rc: Rc<Channel>) -> Value {
        Value::from_rc_ptr(TAG_CHANNEL, rc)
    }
    pub fn mutable_array(items: Vec<Value>) -> Value {
        let rc = Rc::new(MutableArray {
            items: RefCell::new(items),
        });
        // Cold data-cycle constructor (CORE-2): the array can hold values
        // that reach back to the array itself (e.g. an array pushed into
        // itself) with no closure on the cycle.
        crate::cycle::register_candidate(crate::cycle::GcNode::MutableArray(Rc::downgrade(&rc)));
        Value::from_rc_ptr(TAG_MUTABLE_ARRAY, rc)
    }
    pub fn mutable_array_from_rc(rc: Rc<MutableArray>) -> Value {
        Value::from_rc_ptr(TAG_MUTABLE_ARRAY, rc)
    }
    pub fn mutable_cell(value: Value) -> Value {
        let rc = Rc::new(MutableCell {
            value: RefCell::new(value),
        });
        // Cold data-cycle constructor (CORE-2): the cell's slot can close a
        // closure-free cycle (e.g. a cell set to a list containing the cell).
        crate::cycle::register_candidate(crate::cycle::GcNode::MutableCell(Rc::downgrade(&rc)));
        Value::from_rc_ptr(TAG_MUTABLE_CELL, rc)
    }
    pub fn mutable_cell_from_rc(rc: Rc<MutableCell>) -> Value {
        Value::from_rc_ptr(TAG_MUTABLE_CELL, rc)
    }
}

// Const-compatible boxed encoding (no function calls)
const fn make_boxed_const(tag: u64, payload: u64) -> u64 {
    BOX_MASK | (tag << 45) | (payload & PAYLOAD_MASK)
}

// ── Accessors ─────────────────────────────────────────────────────

impl Value {
    /// Get the raw bits (for debugging/testing).
    #[inline(always)]
    pub fn raw_bits(&self) -> u64 {
        self.0
    }

    /// Construct a Value from raw NaN-boxed bits.
    ///
    /// # Safety
    ///
    /// Caller must ensure `bits` represents a valid NaN-boxed value.
    /// Symbol and keyword keys must belong to the current thread's interner.
    /// Heap pointers must belong to this thread, be valid, and have their Rc
    /// ownership accounted for (the caller must ensure the refcount is correct).
    /// Raw bits are not a portable serialization of symbols, keywords, or heap values.
    #[inline(always)]
    pub unsafe fn from_raw_bits(bits: u64) -> Value {
        Value(bits, PhantomData)
    }

    /// Get the NaN-boxing tag of a boxed value (0-63).
    /// Returns `None` for non-boxed values (floats).
    #[inline(always)]
    pub fn raw_tag(&self) -> Option<u64> {
        if is_boxed(self.0) {
            Some(get_tag(self.0))
        } else {
            None
        }
    }

    /// Borrow the underlying NativeFn without bumping the Rc refcount.
    /// SAFETY: The returned reference is valid as long as this Value is alive.
    #[inline(always)]
    pub fn as_native_fn_ref(&self) -> Option<&NativeFn> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_NATIVE_FN {
            Some(unsafe { self.borrow_ref::<NativeFn>() })
        } else {
            None
        }
    }

    /// Check if this is a float (non-boxed).
    #[inline(always)]
    pub fn is_float(&self) -> bool {
        !is_boxed(self.0)
    }

    /// Recover an Rc<T> pointer from the payload WITHOUT consuming ownership.
    /// This increments the refcount (returns a new Rc).
    #[inline(always)]
    unsafe fn get_rc<T>(&self) -> Rc<T> {
        let payload = get_payload(self.0);
        let ptr = payload_to_ptr(payload) as *const T;
        Rc::increment_strong_count(ptr);
        Rc::from_raw(ptr)
    }

    /// Borrow the underlying T from a heap-tagged Value.
    /// SAFETY: caller must ensure the tag matches and T is correct.
    #[inline(always)]
    unsafe fn borrow_ref<T>(&self) -> &T {
        let payload = get_payload(self.0);
        let ptr = payload_to_ptr(payload) as *const T;
        &*ptr
    }

    /// Pattern-match friendly view of this value.
    /// For heap types, this bumps the Rc refcount.
    pub fn view(&self) -> ValueView {
        if !is_boxed(self.0) {
            return ValueView::Float(f64::from_bits(self.0));
        }
        let tag = get_tag(self.0);
        match tag {
            TAG_NIL => ValueView::Nil,
            TAG_FALSE => ValueView::Bool(false),
            TAG_TRUE => ValueView::Bool(true),
            TAG_INT_SMALL => {
                let payload = get_payload(self.0);
                let val = if payload & INT_SIGN_BIT != 0 {
                    (payload | !PAYLOAD_MASK) as i64
                } else {
                    payload as i64
                };
                ValueView::Int(val)
            }
            TAG_CHAR => {
                let payload = get_payload(self.0);
                ValueView::Char(unsafe { char::from_u32_unchecked(payload as u32) })
            }
            TAG_SYMBOL => {
                let payload = get_payload(self.0);
                ValueView::Symbol(bits_to_spur(payload as u32))
            }
            TAG_KEYWORD => {
                let payload = get_payload(self.0);
                ValueView::Keyword(bits_to_spur(payload as u32))
            }
            TAG_INT_BIG => {
                let val = unsafe { *self.borrow_ref::<i64>() };
                ValueView::Int(val)
            }
            TAG_BIGINT => ValueView::BigInt(unsafe { self.get_rc::<BigInt>() }),
            TAG_RATIONAL => ValueView::Rational(unsafe { self.get_rc::<BigRational>() }),
            TAG_COMPLEX => ValueView::Complex(unsafe { self.get_rc::<SemaComplex>() }),
            // SAFETY: every TAG_X arm below calls `get_rc::<T>()` where T matches the
            // type stored by the corresponding Value::<x>() constructor. The Clone and
            // Drop impls elsewhere in this file mirror this dispatch table — when adding
            // a new tag here, update both. The tag check above each branch is what makes
            // the transmute inside get_rc sound.
            TAG_STRING => ValueView::String(unsafe { self.get_rc::<String>() }),
            TAG_LIST => ValueView::List(unsafe { self.get_rc::<Vec<Value>>() }),
            TAG_VECTOR => ValueView::Vector(unsafe { self.get_rc::<Vec<Value>>() }),
            TAG_MAP => ValueView::Map(unsafe { self.get_rc::<BTreeMap<Value, Value>>() }),
            TAG_HASHMAP => {
                ValueView::HashMap(unsafe { self.get_rc::<hashbrown::HashMap<Value, Value>>() })
            }
            TAG_LAMBDA => ValueView::Lambda(unsafe { self.get_rc::<Lambda>() }),
            TAG_MACRO => ValueView::Macro(unsafe { self.get_rc::<Macro>() }),
            TAG_NATIVE_FN => ValueView::NativeFn(unsafe { self.get_rc::<NativeFn>() }),
            TAG_PROMPT => ValueView::Prompt(unsafe { self.get_rc::<Prompt>() }),
            TAG_MESSAGE => ValueView::Message(unsafe { self.get_rc::<Message>() }),
            TAG_CONVERSATION => ValueView::Conversation(unsafe { self.get_rc::<Conversation>() }),
            TAG_TOOL_DEF => ValueView::ToolDef(unsafe { self.get_rc::<ToolDefinition>() }),
            TAG_AGENT => ValueView::Agent(unsafe { self.get_rc::<Agent>() }),
            TAG_THUNK => ValueView::Thunk(unsafe { self.get_rc::<Thunk>() }),
            TAG_RECORD => ValueView::Record(unsafe { self.get_rc::<Record>() }),
            TAG_BYTEVECTOR => ValueView::Bytevector(unsafe { self.get_rc::<Vec<u8>>() }),
            TAG_MULTIMETHOD => ValueView::MultiMethod(unsafe { self.get_rc::<MultiMethod>() }),
            TAG_STREAM => ValueView::Stream(unsafe { self.get_rc::<StreamBox>() }),
            TAG_F64_ARRAY => ValueView::F64Array(unsafe { self.get_rc::<Vec<f64>>() }),
            TAG_I64_ARRAY => ValueView::I64Array(unsafe { self.get_rc::<Vec<i64>>() }),
            TAG_ASYNC_PROMISE => ValueView::AsyncPromise(unsafe { self.get_rc::<AsyncPromise>() }),
            TAG_CHANNEL => ValueView::Channel(unsafe { self.get_rc::<Channel>() }),
            TAG_MUTABLE_ARRAY => ValueView::MutableArray(unsafe { self.get_rc::<MutableArray>() }),
            TAG_MUTABLE_CELL => ValueView::MutableCell(unsafe { self.get_rc::<MutableCell>() }),
            _ => unreachable!("invalid NaN-boxed tag: {}", tag),
        }
    }

    /// Borrowing view — like `view()` but returns references instead of
    /// bumping Rc refcounts.  Use this in hot paths like `PartialEq`,
    /// `Hash`, `Ord`, and `Display`.
    #[inline(always)]
    pub fn view_ref(&self) -> ValueViewRef<'_> {
        if !is_boxed(self.0) {
            return ValueViewRef::Float(f64::from_bits(self.0));
        }
        let tag = get_tag(self.0);
        match tag {
            TAG_NIL => ValueViewRef::Nil,
            TAG_FALSE => ValueViewRef::Bool(false),
            TAG_TRUE => ValueViewRef::Bool(true),
            TAG_INT_SMALL => {
                let payload = get_payload(self.0);
                let val = if payload & INT_SIGN_BIT != 0 {
                    (payload | !PAYLOAD_MASK) as i64
                } else {
                    payload as i64
                };
                ValueViewRef::Int(val)
            }
            TAG_CHAR => {
                let payload = get_payload(self.0);
                ValueViewRef::Char(unsafe { char::from_u32_unchecked(payload as u32) })
            }
            TAG_SYMBOL => {
                let payload = get_payload(self.0);
                ValueViewRef::Symbol(bits_to_spur(payload as u32))
            }
            TAG_KEYWORD => {
                let payload = get_payload(self.0);
                ValueViewRef::Keyword(bits_to_spur(payload as u32))
            }
            TAG_INT_BIG => {
                let val = unsafe { *self.borrow_ref::<i64>() };
                ValueViewRef::Int(val)
            }
            TAG_BIGINT => ValueViewRef::BigInt(unsafe { self.borrow_ref::<BigInt>() }),
            TAG_RATIONAL => ValueViewRef::Rational(unsafe { self.borrow_ref::<BigRational>() }),
            TAG_COMPLEX => ValueViewRef::Complex(unsafe { self.borrow_ref::<SemaComplex>() }),
            // SAFETY: same tag/type correspondence as view() — see the
            // comment in view().  borrow_ref returns &T without touching
            // the refcount.
            TAG_STRING => ValueViewRef::String(unsafe { self.borrow_ref::<String>() }),
            TAG_LIST => ValueViewRef::List(unsafe { self.borrow_ref::<Vec<Value>>() }),
            TAG_VECTOR => ValueViewRef::Vector(unsafe { self.borrow_ref::<Vec<Value>>() }),
            TAG_MAP => ValueViewRef::Map(unsafe { self.borrow_ref::<BTreeMap<Value, Value>>() }),
            TAG_HASHMAP => ValueViewRef::HashMap(unsafe {
                self.borrow_ref::<hashbrown::HashMap<Value, Value>>()
            }),
            TAG_LAMBDA => ValueViewRef::Lambda(unsafe { self.borrow_ref::<Lambda>() }),
            TAG_MACRO => ValueViewRef::Macro(unsafe { self.borrow_ref::<Macro>() }),
            TAG_NATIVE_FN => ValueViewRef::NativeFn(unsafe { self.borrow_ref::<NativeFn>() }),
            TAG_PROMPT => ValueViewRef::Prompt(unsafe { self.borrow_ref::<Prompt>() }),
            TAG_MESSAGE => ValueViewRef::Message(unsafe { self.borrow_ref::<Message>() }),
            TAG_CONVERSATION => {
                ValueViewRef::Conversation(unsafe { self.borrow_ref::<Conversation>() })
            }
            TAG_TOOL_DEF => ValueViewRef::ToolDef(unsafe { self.borrow_ref::<ToolDefinition>() }),
            TAG_AGENT => ValueViewRef::Agent(unsafe { self.borrow_ref::<Agent>() }),
            TAG_THUNK => ValueViewRef::Thunk(unsafe { self.borrow_ref::<Thunk>() }),
            TAG_RECORD => ValueViewRef::Record(unsafe { self.borrow_ref::<Record>() }),
            TAG_BYTEVECTOR => ValueViewRef::Bytevector(unsafe { self.borrow_ref::<Vec<u8>>() }),
            TAG_MULTIMETHOD => {
                ValueViewRef::MultiMethod(unsafe { self.borrow_ref::<MultiMethod>() })
            }
            TAG_STREAM => ValueViewRef::Stream(unsafe { self.borrow_ref::<StreamBox>() }),
            TAG_F64_ARRAY => ValueViewRef::F64Array(unsafe { self.borrow_ref::<Vec<f64>>() }),
            TAG_I64_ARRAY => ValueViewRef::I64Array(unsafe { self.borrow_ref::<Vec<i64>>() }),
            TAG_ASYNC_PROMISE => {
                ValueViewRef::AsyncPromise(unsafe { self.borrow_ref::<AsyncPromise>() })
            }
            TAG_CHANNEL => ValueViewRef::Channel(unsafe { self.borrow_ref::<Channel>() }),
            TAG_MUTABLE_ARRAY => {
                ValueViewRef::MutableArray(unsafe { self.borrow_ref::<MutableArray>() })
            }
            TAG_MUTABLE_CELL => {
                ValueViewRef::MutableCell(unsafe { self.borrow_ref::<MutableCell>() })
            }
            _ => unreachable!("invalid NaN-boxed tag: {}", tag),
        }
    }

    /// Data pointer of the heap allocation behind this value — the cycle
    /// collector's node identity. `None` for floats and immediates.
    pub(crate) fn heap_ptr(&self) -> Option<*const u8> {
        if !is_boxed(self.0) {
            return None;
        }
        if is_immediate_tag(get_tag(self.0)) {
            return None;
        }
        Some(payload_to_ptr(get_payload(self.0)))
    }

    /// `Rc::strong_count` of the heap allocation behind this value, read
    /// without perturbing the count (the collector's trial-deletion seed).
    /// `None` for floats and immediates.
    pub(crate) fn heap_strong_count(&self) -> Option<usize> {
        let ptr = self.heap_ptr()?;
        // SAFETY: `ptr` is a live heap payload pointer for this value (guaranteed
        // by `heap_ptr`'s tag/boxed checks), and every heap tag's `RcBox` header
        // sits at the same `RC_HEADER` offset (the invariant `Clone`/`Drop` rely
        // on, pinned by `tests::rc_header_matches_std_layout`).
        Some(unsafe { rc_strong_cell(ptr).get() })
    }

    // -- Typed accessors (ergonomic, avoid full view match) --

    #[inline(always)]
    pub fn type_name(&self) -> &'static str {
        if !is_boxed(self.0) {
            return "float";
        }
        match get_tag(self.0) {
            TAG_NIL => "nil",
            TAG_FALSE | TAG_TRUE => "bool",
            TAG_INT_SMALL | TAG_INT_BIG | TAG_BIGINT => "int",
            TAG_RATIONAL => "rational",
            TAG_COMPLEX => "complex",
            TAG_CHAR => "char",
            TAG_SYMBOL => "symbol",
            TAG_KEYWORD => "keyword",
            TAG_STRING => "string",
            TAG_LIST => "list",
            TAG_VECTOR => "vector",
            TAG_MAP => "map",
            TAG_HASHMAP => "hashmap",
            TAG_LAMBDA => "lambda",
            TAG_MACRO => "macro",
            TAG_NATIVE_FN => "native-fn",
            TAG_PROMPT => "prompt",
            TAG_MESSAGE => "message",
            TAG_CONVERSATION => "conversation",
            TAG_TOOL_DEF => "tool",
            TAG_AGENT => "agent",
            TAG_THUNK => "promise",
            TAG_RECORD => "record",
            TAG_BYTEVECTOR => "bytevector",
            TAG_MULTIMETHOD => "multimethod",
            TAG_STREAM => "stream",
            TAG_F64_ARRAY => "f64-array",
            TAG_I64_ARRAY => "i64-array",
            TAG_ASYNC_PROMISE => "async-promise",
            TAG_CHANNEL => "channel",
            TAG_MUTABLE_ARRAY => "mutable-array",
            TAG_MUTABLE_CELL => "mutable-cell",
            _ => "unknown",
        }
    }

    #[inline(always)]
    pub fn is_nil(&self) -> bool {
        self.0 == Value::NIL.0
    }

    #[inline(always)]
    pub fn is_truthy(&self) -> bool {
        self.0 != Value::NIL.0 && self.0 != Value::FALSE.0
    }

    #[inline(always)]
    pub fn is_falsy(&self) -> bool {
        !self.is_truthy()
    }

    #[inline(always)]
    pub fn is_bool(&self) -> bool {
        self.0 == Value::TRUE.0 || self.0 == Value::FALSE.0
    }

    #[inline(always)]
    pub fn is_int(&self) -> bool {
        is_boxed(self.0) && matches!(get_tag(self.0), TAG_INT_SMALL | TAG_INT_BIG)
    }

    #[inline(always)]
    pub fn is_bigint(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_BIGINT
    }

    #[inline(always)]
    pub fn is_rational(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_RATIONAL
    }

    #[inline(always)]
    pub fn is_complex(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_COMPLEX
    }

    #[inline(always)]
    pub fn is_symbol(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_SYMBOL
    }

    #[inline(always)]
    pub fn is_keyword(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_KEYWORD
    }

    #[inline(always)]
    pub fn is_string(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_STRING
    }

    #[inline(always)]
    pub fn is_list(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_LIST
    }

    #[inline(always)]
    pub fn is_pair(&self) -> bool {
        if let Some(items) = self.as_list() {
            !items.is_empty()
        } else {
            false
        }
    }

    #[inline(always)]
    pub fn is_vector(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_VECTOR
    }

    #[inline(always)]
    pub fn is_map(&self) -> bool {
        is_boxed(self.0) && matches!(get_tag(self.0), TAG_MAP | TAG_HASHMAP)
    }

    #[inline(always)]
    pub fn is_lambda(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_LAMBDA
    }

    #[inline(always)]
    pub fn is_native_fn(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_NATIVE_FN
    }

    #[inline(always)]
    pub fn is_thunk(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_THUNK
    }

    #[inline(always)]
    pub fn is_async_promise(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_ASYNC_PROMISE
    }
    #[inline(always)]
    pub fn is_channel(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_CHANNEL
    }

    #[inline(always)]
    pub fn is_record(&self) -> bool {
        is_boxed(self.0) && get_tag(self.0) == TAG_RECORD
    }

    #[inline(always)]
    pub fn as_int(&self) -> Option<i64> {
        if !is_boxed(self.0) {
            return None;
        }
        match get_tag(self.0) {
            TAG_INT_SMALL => {
                let payload = get_payload(self.0);
                let val = if payload & INT_SIGN_BIT != 0 {
                    (payload | !PAYLOAD_MASK) as i64
                } else {
                    payload as i64
                };
                Some(val)
            }
            TAG_INT_BIG => Some(unsafe { *self.borrow_ref::<i64>() }),
            _ => None,
        }
    }

    /// Lift any integer Value (fixnum, int-big, or bignum) to `BigInt`.
    /// `None` for non-integers.
    pub fn as_bigint(&self) -> Option<BigInt> {
        match self.view_ref() {
            ValueViewRef::Int(n) => Some(BigInt::from(n)),
            ValueViewRef::BigInt(n) => Some(n.clone()),
            _ => None,
        }
    }

    /// Lift any exact Value (fixnum, bignum, or rational) to `BigRational`.
    /// `None` for non-exact-numeric Values (including floats).
    pub fn as_rational(&self) -> Option<BigRational> {
        match self.view_ref() {
            ValueViewRef::Int(n) => Some(BigRational::from(BigInt::from(n))),
            ValueViewRef::BigInt(n) => Some(BigRational::from(n.clone())),
            ValueViewRef::Rational(r) => Some(r.clone()),
            _ => None,
        }
    }

    /// Lift any numeric Value into the tower type for arithmetic. `None` for
    /// non-numbers.
    pub fn as_number(&self) -> Option<SemaNumber> {
        match self.view_ref() {
            ValueViewRef::Int(n) => Some(SemaNumber::from_i64(n)),
            ValueViewRef::BigInt(n) => Some(SemaNumber::Integer(n.clone())),
            ValueViewRef::Rational(r) => Some(SemaNumber::Rational(r.clone())),
            ValueViewRef::Complex(c) => Some(SemaNumber::Complex(Box::new(c.clone()))),
            ValueViewRef::Float(f) => Some(SemaNumber::Real(f)),
            _ => None,
        }
    }

    /// Lower a tower number to the tightest Value.
    pub fn from_number(n: SemaNumber) -> Value {
        match n.normalize() {
            SemaNumber::Integer(big) => Value::from_bigint(big),
            SemaNumber::Rational(r) => Value::rational(r),
            SemaNumber::Real(f) => Value::float(f),
            SemaNumber::Complex(c) => Value::from_rc_ptr(TAG_COMPLEX, Rc::new(*c)),
        }
    }

    /// Lift a complex Value to the tower's `Complex` component pair. `None`
    /// for non-complex Values.
    pub fn as_complex(&self) -> Option<SemaComplex> {
        if let ValueViewRef::Complex(c) = self.view_ref() {
            Some(c.clone())
        } else {
            None
        }
    }

    /// Convert a user-supplied integer to a `usize` index/count, rejecting
    /// non-integers and negative values. Centralizes the negativity guard that
    /// `list/take`, `list/drop`, `string/repeat` (and the Pattern-A audit sites)
    /// all need — a bare `as usize` would wrap a negative `i64` to a huge value
    /// and trigger an OOM allocation or out-of-bounds panic.
    pub fn as_index(&self, name: &str) -> Result<usize, SemaError> {
        let n = self.as_int().ok_or_else(|| {
            SemaError::type_error("int", self.type_name())
                .with_hint(format!("{name}: argument must be an integer"))
        })?;
        if n < 0 {
            return Err(SemaError::eval(format!(
                "{name}: expected a non-negative integer, got {n}"
            ))
            .with_hint("pass 0 or a positive integer"));
        }
        Ok(n as usize)
    }

    #[inline(always)]
    pub fn as_float(&self) -> Option<f64> {
        if !is_boxed(self.0) {
            return Some(f64::from_bits(self.0));
        }
        match get_tag(self.0) {
            TAG_INT_SMALL => {
                let payload = get_payload(self.0);
                let val = if payload & INT_SIGN_BIT != 0 {
                    (payload | !PAYLOAD_MASK) as i64
                } else {
                    payload as i64
                };
                Some(val as f64)
            }
            TAG_INT_BIG => Some(unsafe { *self.borrow_ref::<i64>() } as f64),
            _ => None,
        }
    }

    #[inline(always)]
    pub fn as_bool(&self) -> Option<bool> {
        if self.0 == Value::TRUE.0 {
            Some(true)
        } else if self.0 == Value::FALSE.0 {
            Some(false)
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn as_str(&self) -> Option<&str> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_STRING {
            Some(unsafe { self.borrow_ref::<String>() })
        } else {
            None
        }
    }

    pub fn as_string_rc(&self) -> Option<Rc<String>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_STRING {
            Some(unsafe { self.get_rc::<String>() })
        } else {
            None
        }
    }

    pub fn as_symbol(&self) -> Option<String> {
        self.as_symbol_spur().map(resolve)
    }

    pub fn as_symbol_spur(&self) -> Option<Spur> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_SYMBOL {
            let payload = get_payload(self.0);
            Some(bits_to_spur(payload as u32))
        } else {
            None
        }
    }

    pub fn as_keyword(&self) -> Option<String> {
        self.as_keyword_spur().map(resolve)
    }

    pub fn as_keyword_spur(&self) -> Option<Spur> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_KEYWORD {
            let payload = get_payload(self.0);
            Some(bits_to_spur(payload as u32))
        } else {
            None
        }
    }

    pub fn as_char(&self) -> Option<char> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_CHAR {
            let payload = get_payload(self.0);
            char::from_u32(payload as u32)
        } else {
            None
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_LIST {
            Some(unsafe { self.borrow_ref::<Vec<Value>>() })
        } else {
            None
        }
    }

    pub fn as_list_rc(&self) -> Option<Rc<Vec<Value>>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_LIST {
            Some(unsafe { self.get_rc::<Vec<Value>>() })
        } else {
            None
        }
    }

    /// Returns the contents as a slice if this is a list OR a vector.
    pub fn as_seq(&self) -> Option<&[Value]> {
        self.as_list().or_else(|| self.as_vector())
    }

    pub fn as_vector(&self) -> Option<&[Value]> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_VECTOR {
            Some(unsafe { self.borrow_ref::<Vec<Value>>() })
        } else {
            None
        }
    }

    pub fn as_vector_rc(&self) -> Option<Rc<Vec<Value>>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_VECTOR {
            Some(unsafe { self.get_rc::<Vec<Value>>() })
        } else {
            None
        }
    }

    pub fn as_map_rc(&self) -> Option<Rc<BTreeMap<Value, Value>>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_MAP {
            Some(unsafe { self.get_rc::<BTreeMap<Value, Value>>() })
        } else {
            None
        }
    }

    pub fn as_hashmap_rc(&self) -> Option<Rc<hashbrown::HashMap<Value, Value>>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_HASHMAP {
            Some(unsafe { self.get_rc::<hashbrown::HashMap<Value, Value>>() })
        } else {
            None
        }
    }

    /// Borrow the underlying HashMap without bumping the Rc refcount.
    #[inline(always)]
    pub fn as_hashmap_ref(&self) -> Option<&hashbrown::HashMap<Value, Value>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_HASHMAP {
            Some(unsafe { self.borrow_ref::<hashbrown::HashMap<Value, Value>>() })
        } else {
            None
        }
    }

    /// Borrow the underlying BTreeMap without bumping the Rc refcount.
    #[inline(always)]
    pub fn as_map_ref(&self) -> Option<&BTreeMap<Value, Value>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_MAP {
            Some(unsafe { self.borrow_ref::<BTreeMap<Value, Value>>() })
        } else {
            None
        }
    }

    /// If this is a hashmap with refcount==1, mutate it in place.
    /// Returns `None` if not a hashmap or if shared (refcount > 1).
    /// SAFETY: relies on no other references to the inner data existing.
    #[inline(always)]
    pub fn with_hashmap_mut_if_unique<R>(
        &self,
        f: impl FnOnce(&mut hashbrown::HashMap<Value, Value>) -> R,
    ) -> Option<R> {
        if !is_boxed(self.0) || get_tag(self.0) != TAG_HASHMAP {
            return None;
        }
        let payload = get_payload(self.0);
        let ptr = payload_to_ptr(payload) as *const hashbrown::HashMap<Value, Value>;
        let rc = std::mem::ManuallyDrop::new(unsafe { Rc::from_raw(ptr) });
        if Rc::strong_count(&rc) != 1 {
            return None;
        }
        // strong_count==1: we are the sole owner, safe to mutate
        let ptr_mut = ptr as *mut hashbrown::HashMap<Value, Value>;
        Some(f(unsafe { &mut *ptr_mut }))
    }

    /// If this is a map (BTreeMap) with refcount==1, mutate it in place.
    /// Returns `None` if not a map or if shared (refcount > 1).
    #[inline(always)]
    pub fn with_map_mut_if_unique<R>(
        &self,
        f: impl FnOnce(&mut BTreeMap<Value, Value>) -> R,
    ) -> Option<R> {
        if !is_boxed(self.0) || get_tag(self.0) != TAG_MAP {
            return None;
        }
        let payload = get_payload(self.0);
        let ptr = payload_to_ptr(payload) as *const BTreeMap<Value, Value>;
        let rc = std::mem::ManuallyDrop::new(unsafe { Rc::from_raw(ptr) });
        if Rc::strong_count(&rc) != 1 {
            return None;
        }
        let ptr_mut = ptr as *mut BTreeMap<Value, Value>;
        Some(f(unsafe { &mut *ptr_mut }))
    }

    /// Consume this Value and extract the inner Rc without a refcount bump.
    /// Returns `Err(self)` if not a hashmap.
    pub fn into_hashmap_rc(self) -> Result<Rc<hashbrown::HashMap<Value, Value>>, Value> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_HASHMAP {
            let payload = get_payload(self.0);
            let ptr = payload_to_ptr(payload) as *const hashbrown::HashMap<Value, Value>;
            // Prevent Drop from decrementing the refcount — we're taking ownership
            std::mem::forget(self);
            Ok(unsafe { Rc::from_raw(ptr) })
        } else {
            Err(self)
        }
    }

    /// Consume this Value and extract the inner Rc without a refcount bump.
    /// Returns `Err(self)` if not a map.
    pub fn into_map_rc(self) -> Result<Rc<BTreeMap<Value, Value>>, Value> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_MAP {
            let payload = get_payload(self.0);
            let ptr = payload_to_ptr(payload) as *const BTreeMap<Value, Value>;
            std::mem::forget(self);
            Ok(unsafe { Rc::from_raw(ptr) })
        } else {
            Err(self)
        }
    }

    pub fn as_lambda_rc(&self) -> Option<Rc<Lambda>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_LAMBDA {
            Some(unsafe { self.get_rc::<Lambda>() })
        } else {
            None
        }
    }

    pub fn as_macro_rc(&self) -> Option<Rc<Macro>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_MACRO {
            Some(unsafe { self.get_rc::<Macro>() })
        } else {
            None
        }
    }

    pub fn as_native_fn_rc(&self) -> Option<Rc<NativeFn>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_NATIVE_FN {
            Some(unsafe { self.get_rc::<NativeFn>() })
        } else {
            None
        }
    }

    pub fn as_thunk_rc(&self) -> Option<Rc<Thunk>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_THUNK {
            Some(unsafe { self.get_rc::<Thunk>() })
        } else {
            None
        }
    }

    pub fn as_record(&self) -> Option<&Record> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_RECORD {
            Some(unsafe { self.borrow_ref::<Record>() })
        } else {
            None
        }
    }

    pub fn as_record_rc(&self) -> Option<Rc<Record>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_RECORD {
            Some(unsafe { self.get_rc::<Record>() })
        } else {
            None
        }
    }

    pub fn as_bytevector(&self) -> Option<&[u8]> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_BYTEVECTOR {
            Some(unsafe { self.borrow_ref::<Vec<u8>>() })
        } else {
            None
        }
    }

    pub fn as_bytevector_rc(&self) -> Option<Rc<Vec<u8>>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_BYTEVECTOR {
            Some(unsafe { self.get_rc::<Vec<u8>>() })
        } else {
            None
        }
    }

    pub fn as_f64_array(&self) -> Option<&[f64]> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_F64_ARRAY {
            Some(unsafe { self.borrow_ref::<Vec<f64>>() })
        } else {
            None
        }
    }

    pub fn as_f64_array_rc(&self) -> Option<Rc<Vec<f64>>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_F64_ARRAY {
            Some(unsafe { self.get_rc::<Vec<f64>>() })
        } else {
            None
        }
    }

    pub fn as_i64_array(&self) -> Option<&[i64]> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_I64_ARRAY {
            Some(unsafe { self.borrow_ref::<Vec<i64>>() })
        } else {
            None
        }
    }

    pub fn as_i64_array_rc(&self) -> Option<Rc<Vec<i64>>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_I64_ARRAY {
            Some(unsafe { self.get_rc::<Vec<i64>>() })
        } else {
            None
        }
    }

    pub fn as_stream(&self) -> Option<&StreamBox> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_STREAM {
            Some(unsafe { self.borrow_ref::<StreamBox>() })
        } else {
            None
        }
    }

    pub fn as_stream_rc(&self) -> Option<Rc<StreamBox>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_STREAM {
            Some(unsafe { self.get_rc::<StreamBox>() })
        } else {
            None
        }
    }

    pub fn as_prompt_rc(&self) -> Option<Rc<Prompt>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_PROMPT {
            Some(unsafe { self.get_rc::<Prompt>() })
        } else {
            None
        }
    }

    pub fn as_message_rc(&self) -> Option<Rc<Message>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_MESSAGE {
            Some(unsafe { self.get_rc::<Message>() })
        } else {
            None
        }
    }

    pub fn as_conversation_rc(&self) -> Option<Rc<Conversation>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_CONVERSATION {
            Some(unsafe { self.get_rc::<Conversation>() })
        } else {
            None
        }
    }

    pub fn as_tool_def_rc(&self) -> Option<Rc<ToolDefinition>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_TOOL_DEF {
            Some(unsafe { self.get_rc::<ToolDefinition>() })
        } else {
            None
        }
    }

    pub fn as_agent_rc(&self) -> Option<Rc<Agent>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_AGENT {
            Some(unsafe { self.get_rc::<Agent>() })
        } else {
            None
        }
    }

    pub fn as_multimethod_rc(&self) -> Option<Rc<MultiMethod>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_MULTIMETHOD {
            Some(unsafe { self.get_rc::<MultiMethod>() })
        } else {
            None
        }
    }

    pub fn as_mutable_array(&self) -> Option<&MutableArray> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_MUTABLE_ARRAY {
            Some(unsafe { self.borrow_ref::<MutableArray>() })
        } else {
            None
        }
    }

    pub fn as_mutable_array_rc(&self) -> Option<Rc<MutableArray>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_MUTABLE_ARRAY {
            Some(unsafe { self.get_rc::<MutableArray>() })
        } else {
            None
        }
    }

    pub fn as_mutable_cell(&self) -> Option<&MutableCell> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_MUTABLE_CELL {
            Some(unsafe { self.borrow_ref::<MutableCell>() })
        } else {
            None
        }
    }

    pub fn as_mutable_cell_rc(&self) -> Option<Rc<MutableCell>> {
        if is_boxed(self.0) && get_tag(self.0) == TAG_MUTABLE_CELL {
            Some(unsafe { self.get_rc::<MutableCell>() })
        } else {
            None
        }
    }

    /// True for interior-mutable containers (mutable arrays and cells), whose
    /// contents can change after a map insertion. Map constructors reject
    /// these as keys — a mutated key would silently corrupt lookup order.
    #[inline(always)]
    pub fn is_mutable_container(&self) -> bool {
        is_boxed(self.0) && matches!(get_tag(self.0), TAG_MUTABLE_ARRAY | TAG_MUTABLE_CELL)
    }

    /// True if this value is, or transitively contains, an interior-mutable
    /// container. Map keys must be deeply immutable: a vector wrapping a
    /// mutable array still mutates underneath the map, corrupting lookup
    /// order just as a bare mutable key would (Ord recurses into container
    /// elements). Iterative worklist — no visited set or depth cap needed
    /// because the walk never descends into a mutable container (it returns
    /// true on sight) and cycles are only constructible through one.
    pub fn contains_mutable_container(&self) -> bool {
        fn scan(v: &Value, pending: &mut Vec<Value>) -> bool {
            if v.is_mutable_container() {
                return true;
            }
            match v.view_ref() {
                ValueViewRef::List(items) | ValueViewRef::Vector(items) => {
                    pending.extend(items.iter().cloned());
                }
                ValueViewRef::Map(m) => {
                    for (k, val) in m.iter() {
                        pending.push(k.clone());
                        pending.push(val.clone());
                    }
                }
                ValueViewRef::HashMap(m) => {
                    for (k, val) in m.iter() {
                        pending.push(k.clone());
                        pending.push(val.clone());
                    }
                }
                ValueViewRef::Record(r) => pending.extend(r.fields.iter().cloned()),
                _ => {}
            }
            false
        }
        let mut pending = Vec::new();
        if scan(self, &mut pending) {
            return true;
        }
        while let Some(v) = pending.pop() {
            if scan(&v, &mut pending) {
                return true;
            }
        }
        false
    }

    /// True when structural equality can report false for this value compared
    /// with itself. Such values cannot be map keys because a lookup cannot
    /// find the inserted key again.
    pub fn contains_non_reflexive_value(&self) -> bool {
        fn scan(v: &Value, pending: &mut Vec<Value>) -> bool {
            match v.view_ref() {
                ValueViewRef::Float(n) => n.is_nan(),
                ValueViewRef::Complex(n) => {
                    matches!(&n.re, SemaNumber::Real(value) if value.is_nan())
                        || matches!(&n.im, SemaNumber::Real(value) if value.is_nan())
                }
                ValueViewRef::List(items) | ValueViewRef::Vector(items) => {
                    pending.extend(items.iter().cloned());
                    false
                }
                ValueViewRef::Map(map) => {
                    for (key, value) in map {
                        pending.push(key.clone());
                        pending.push(value.clone());
                    }
                    false
                }
                ValueViewRef::HashMap(map) => {
                    for (key, value) in map {
                        pending.push(key.clone());
                        pending.push(value.clone());
                    }
                    false
                }
                ValueViewRef::Record(record) => {
                    pending.extend(record.fields.iter().cloned());
                    false
                }
                _ => false,
            }
        }

        let mut pending = vec![self.clone()];
        while let Some(value) = pending.pop() {
            if scan(&value, &mut pending) {
                return true;
            }
        }
        false
    }
}

// ── Clone ─────────────────────────────────────────────────────────

/// Byte offset from an `Rc` payload pointer back to its box's strong count.
///
/// `std`'s `RcBox` is `#[repr(C)] { strong: Cell<usize>, weak: Cell<usize>, value: T }`,
/// so for any payload whose alignment fits the two-count header, the value
/// lands exactly one header past the box — on every target the strong count
/// lives at `ptr - RC_HEADER`, the same offset for all heap tags alike. That
/// uniformity is what lets `Clone`/`Drop` bump the refcount without
/// dispatching on the tag.
///
/// Two guards keep this sound: the alignment bound is a compile-time assert
/// per payload type in `from_rc_ptr` (the single boxing funnel), and the
/// header offset itself is pinned against a real `Rc` both by
/// `tests::rc_header_matches_std_layout` and by a debug assertion on every
/// boxing — a std `RcBox` layout change fails loudly instead of corrupting
/// memory.
const RC_HEADER: usize = 2 * std::mem::size_of::<usize>();

/// The strong-count cell of the `RcBox` that owns `ptr`'s payload.
///
/// # Safety
/// `ptr` must have come from `Rc::into_raw` for one of the heap payload types
/// (all satisfy the `RC_HEADER` alignment bound above), and that `Rc`
/// allocation must still be live.
#[inline(always)]
unsafe fn rc_strong_cell<'a>(ptr: *const u8) -> &'a Cell<usize> {
    &*(ptr.sub(RC_HEADER) as *const Cell<usize>)
}

/// Recursion budget for `free_heap_value`'s direct (non-worklist) path: at
/// depths at or below this bound, freeing a nested collection recurses
/// straight through Rust's native call stack instead of allocating and
/// draining a worklist `Vec`. The overwhelming majority of real Sema
/// structures (a handful of list/map levels) never approach this depth, so
/// the direct path is what almost every last-ref drop actually takes —
/// no `Vec::new`/push/pop indirection, just ordinary recursive calls the
/// compiler can inline and branch-predict well. 64 native frames (a few
/// hundred bytes each at most) is far below any realistic stack-overflow
/// threshold while comfortably exceeding realistic nesting depth; beyond it,
/// `free_heap_value` falls back to the worklist spill (see
/// `drop_last_heap_ref`'s original SIGABRT-prevention rationale, preserved
/// below), so teardown of one contiguous run of nested `TAG_LIST`/`TAG_VECTOR`/
/// `TAG_MAP`/`TAG_HASHMAP` (the types this module unrolls onto the worklist)
/// costs only O(1) native frames regardless of how deep that run goes.
///
/// That bound does NOT extend across a non-unrolled heap type (`Record`,
/// `Thunk`, `MutableArray`, `Lambda`, ...) reached mid-teardown: those drop
/// via ordinary Rust drop glue (`drop_leaf_heap_ref`), which recurses into
/// each `Value` field through `Value::drop` — a fresh call with no memory of
/// the depth this module was tracking, i.e. a fresh depth-0 budget. A
/// structure that interleaves such types with runs of nested collections
/// each ≤64 deep therefore costs O(reset-count × 64) native frames in the
/// worst case, not O(1) — accepted as a ~64x narrowing of the overflow
/// margin versus always spilling, since that interleaved shape is contrived
/// and the common case (long pure collection chains) is unaffected.
const DROP_DIRECT_RECURSION_BUDGET: u32 = 64;

/// Typed free for a heap value whose last strong reference is going away:
/// reconstruct the `Rc` (strong count 1) and drop it, running the payload's
/// destructor and releasing the box exactly as a plain `Rc` drop would
/// (including the weak-count bookkeeping). Out of line — `Value::drop`'s hot
/// path is the uniform decrement; this per-tag dispatch is only paid on the
/// final release.
///
/// # Safety
/// `ptr` came from `Rc::into_raw` for the payload type `tag` denotes, and the
/// strong count is exactly 1 (this call consumes that last reference).
///
/// Out of line but deliberately NOT `#[cold]`: workloads that free on every
/// iteration (a throw/catch loop discarding condition maps, a churn loop)
/// make this path hot, and a cold attribute would override the PGO profile's
/// better judgment about its layout.
#[inline(never)]
unsafe fn drop_last_heap_ref(tag: u64, ptr: *const u8) {
    free_heap_value(tag, ptr, 0);
}

/// Free one heap value's last strong reference at nesting `depth` (0 at the
/// drop root, +1 per nested immutable-collection level a recursive free
/// descends into). Depths within [`DROP_DIRECT_RECURSION_BUDGET`] free their
/// children via direct recursive calls; past the budget, this falls back to
/// the iterative worklist spill that the original (always-iterative)
/// implementation used unconditionally.
///
/// # Safety
/// Same contract as [`drop_last_heap_ref`]: `ptr` came from `Rc::into_raw`
/// for the payload type `tag` denotes, with strong count exactly 1.
unsafe fn free_heap_value(tag: u64, ptr: *const u8, depth: u32) {
    if depth > DROP_DIRECT_RECURSION_BUDGET {
        // Deeply nested immutable collections (a 5000-deep nested list, a
        // tree of maps) would otherwise free recursively: dropping the outer
        // `Vec<Value>` drops each child `Value`, whose last-ref free drops
        // *its* `Vec<Value>`, one native frame per level. On the
        // unified-runtime drive path that recursion starts from a deep
        // native baseline and overflows the OS stack (an uncatchable
        // SIGABRT) well before any Sema guard can fire. Flatten it: move
        // each collection's children onto an explicit heap worklist and free
        // them iteratively, so teardown depth from here is O(1) native
        // frames per contiguous run of the unrolled collection types
        // (`TAG_LIST`/`TAG_VECTOR`/`TAG_MAP`/`TAG_HASHMAP`), regardless of how
        // deep that run goes. Only those cycle-free immutable collections are
        // unrolled here; every other payload drops through
        // `drop_leaf_heap_ref` via ordinary Rust drop glue, which re-enters
        // `Value::drop` (and so `free_heap_value`) at a fresh depth 0 for
        // each `Value` field it holds — a structure that interleaves such
        // types with ≤64-deep collection runs costs O(reset-count × 64)
        // frames rather than O(1) (see `DROP_DIRECT_RECURSION_BUDGET` for the
        // accepted margin trade-off this implies).
        let mut worklist: Vec<Value> = Vec::new();
        free_heap_payload(tag, ptr, &mut worklist);
        drain_drop_worklist(worklist);
        return;
    }
    if !take_owned_children(tag, ptr, |child| drop_child_value(child, depth + 1)) {
        drop_leaf_heap_ref(tag, ptr);
    }
}

/// For the three child-bearing immutable collection tags
/// (`TAG_LIST`/`TAG_VECTOR` → `Vec<Value>`, `TAG_MAP` → `BTreeMap`,
/// `TAG_HASHMAP` → `hashbrown::HashMap`), reconstruct the container's `Rc`
/// (strong count 1) and drop it — freeing the container's own allocation
/// exactly once via `Rc::into_inner` — then feed every owned child `Value` to
/// `sink` (for maps, key then value, preserving iteration order), and return
/// `true`. For any other tag, return `false` WITHOUT touching `ptr`, leaving
/// the caller to free that leaf allocation itself.
///
/// This is the single source of truth for which tags own child `Value`s and
/// how they are extracted; the direct-recursion (`free_heap_value`) and
/// worklist-spill (`free_heap_payload`) paths differ only in the `sink` they
/// pass (recurse vs push), so they share this enumeration.
///
/// # Safety
/// `ptr` came from `Rc::into_raw` for the payload type `tag` denotes, and the
/// strong count is exactly 1 — a `true` return consumes that last reference.
unsafe fn take_owned_children(tag: u64, ptr: *const u8, mut sink: impl FnMut(Value)) -> bool {
    match tag {
        TAG_LIST | TAG_VECTOR => {
            let items = Rc::into_inner(Rc::from_raw(ptr as *const Vec<Value>))
                .expect("caller guarantees the last strong reference");
            for value in items {
                sink(value);
            }
        }
        TAG_MAP => {
            let map = Rc::into_inner(Rc::from_raw(ptr as *const BTreeMap<Value, Value>))
                .expect("caller guarantees the last strong reference");
            for (k, v) in map {
                sink(k);
                sink(v);
            }
        }
        TAG_HASHMAP => {
            let map = Rc::into_inner(Rc::from_raw(ptr as *const hashbrown::HashMap<Value, Value>))
                .expect("caller guarantees the last strong reference");
            for (k, v) in map {
                sink(k);
                sink(v);
            }
        }
        _ => return false,
    }
    true
}

/// Drop one child `Value` reached while freeing a collection's contents at
/// `depth`: decrement its refcount, recursing into `free_heap_value` (direct
/// or worklist-spilled, per `depth`) only when this was the last reference.
/// `mem::forget` keeps `Value`'s own `Drop` from re-entering the recursive
/// path this replaces.
#[inline]
unsafe fn drop_child_value(value: Value, depth: u32) {
    drop_value_ref(value, |tag, ptr| free_heap_value(tag, ptr, depth));
}

/// True for the seven immediate (non-heap) tags — values that carry no
/// refcounted allocation and so need no clone/drop bookkeeping. `TAG_NIL..=
/// TAG_KEYWORD` are the contiguous range `0..=6` and `TAG_INT_BIG` (the first
/// heap tag) is `7`, so this single comparison is exactly the set
/// `{TAG_NIL, TAG_FALSE, TAG_TRUE, TAG_INT_SMALL, TAG_CHAR, TAG_SYMBOL,
/// TAG_KEYWORD}`.
#[inline]
fn is_immediate_tag(tag: u64) -> bool {
    tag < TAG_INT_BIG
}

/// Shared refcount-decrement tail for a `Value` being released off a teardown
/// path (a collection child or a worklist entry): skip immediates, otherwise
/// decrement the strong count and, on the last reference, run `on_last(tag,
/// ptr)` — the caller-supplied free (direct-recursive `free_heap_value` for the
/// child path, worklist-spilling `free_heap_payload` for the drain path).
/// `mem::forget` keeps `Value`'s own `Drop` from re-entering the recursive path
/// this replaces.
///
/// # Safety
/// A boxed non-immediate `value` carries a live `Rc::into_raw` pointer (the
/// `rc_strong_cell` contract); on a strong count of 1 `on_last` receives the
/// last reference and must consume it.
#[inline]
unsafe fn drop_value_ref(value: Value, on_last: impl FnOnce(u64, *const u8)) {
    if is_boxed(value.0) {
        let tag = get_tag(value.0);
        if !is_immediate_tag(tag) {
            let ptr = payload_to_ptr(get_payload(value.0));
            let strong = rc_strong_cell(ptr);
            match strong.get() {
                1 => on_last(tag, ptr),
                n => strong.set(n - 1),
            }
        }
    }
    std::mem::forget(value);
}

/// Drain a worklist of children spilled by the depth-budget fallback,
/// freeing each iteratively. Deliberately does NOT call back into
/// `free_heap_value`'s direct path — once a structure's teardown has
/// spilled, it stays on the O(1)-native-frames worklist path for the rest of
/// its depth, which is what makes the budget cutoff safe against arbitrarily
/// deep structures.
unsafe fn drain_drop_worklist(mut worklist: Vec<Value>) {
    while let Some(value) = worklist.pop() {
        drop_value_ref(value, |tag, ptr| free_heap_payload(tag, ptr, &mut worklist));
    }
}

/// Free ONE heap allocation whose last strong reference is going away. For the
/// immutable collection types, move the owned child `Value`s onto `worklist`
/// (so they are freed iteratively by [`drop_last_heap_ref`]) and free only the
/// container's own allocation here; every other payload is dropped normally.
unsafe fn free_heap_payload(tag: u64, ptr: *const u8, worklist: &mut Vec<Value>) {
    if !take_owned_children(tag, ptr, |child| worklist.push(child)) {
        drop_leaf_heap_ref(tag, ptr);
    }
}

/// Drop a single heap payload's last reference via Rust's normal drop glue.
/// The immutable collection tags are intercepted before this by
/// [`free_heap_payload`]; they remain here only as a total fallback.
unsafe fn drop_leaf_heap_ref(tag: u64, ptr: *const u8) {
    match tag {
        TAG_INT_BIG => drop(Rc::from_raw(ptr as *const i64)),
        TAG_BIGINT => drop(Rc::from_raw(ptr as *const BigInt)),
        TAG_RATIONAL => drop(Rc::from_raw(ptr as *const BigRational)),
        TAG_COMPLEX => drop(Rc::from_raw(ptr as *const SemaComplex)),
        TAG_STRING => drop(Rc::from_raw(ptr as *const String)),
        TAG_LIST | TAG_VECTOR => drop(Rc::from_raw(ptr as *const Vec<Value>)),
        TAG_MAP => drop(Rc::from_raw(ptr as *const BTreeMap<Value, Value>)),
        TAG_HASHMAP => drop(Rc::from_raw(ptr as *const hashbrown::HashMap<Value, Value>)),
        TAG_LAMBDA => drop(Rc::from_raw(ptr as *const Lambda)),
        TAG_MACRO => drop(Rc::from_raw(ptr as *const Macro)),
        TAG_NATIVE_FN => drop(Rc::from_raw(ptr as *const NativeFn)),
        TAG_PROMPT => drop(Rc::from_raw(ptr as *const Prompt)),
        TAG_MESSAGE => drop(Rc::from_raw(ptr as *const Message)),
        TAG_CONVERSATION => drop(Rc::from_raw(ptr as *const Conversation)),
        TAG_TOOL_DEF => drop(Rc::from_raw(ptr as *const ToolDefinition)),
        TAG_AGENT => drop(Rc::from_raw(ptr as *const Agent)),
        TAG_THUNK => drop(Rc::from_raw(ptr as *const Thunk)),
        TAG_RECORD => drop(Rc::from_raw(ptr as *const Record)),
        TAG_BYTEVECTOR => drop(Rc::from_raw(ptr as *const Vec<u8>)),
        TAG_MULTIMETHOD => drop(Rc::from_raw(ptr as *const MultiMethod)),
        TAG_STREAM => drop(Rc::from_raw(ptr as *const StreamBox)),
        TAG_F64_ARRAY => drop(Rc::from_raw(ptr as *const Vec<f64>)),
        TAG_I64_ARRAY => drop(Rc::from_raw(ptr as *const Vec<i64>)),
        TAG_ASYNC_PROMISE => drop(Rc::from_raw(ptr as *const AsyncPromise)),
        TAG_CHANNEL => drop(Rc::from_raw(ptr as *const Channel)),
        TAG_MUTABLE_ARRAY => drop(Rc::from_raw(ptr as *const MutableArray)),
        TAG_MUTABLE_CELL => drop(Rc::from_raw(ptr as *const MutableCell)),
        _ => {} // unreachable, but don't panic in drop
    }
}

impl Clone for Value {
    #[inline(always)]
    fn clone(&self) -> Self {
        if !is_boxed(self.0) {
            // Float: trivial copy
            return Value(self.0, PhantomData);
        }
        let tag = get_tag(self.0);
        // Immediates: trivial copy
        if is_immediate_tag(tag) {
            return Value(self.0, PhantomData);
        }
        // Heap pointers: one uniform strong-count bump — the RcBox header
        // sits at the same offset for every heap payload (see RC_HEADER),
        // so no per-tag dispatch is needed.
        debug_assert!(
            (TAG_INT_BIG..=TAG_MUTABLE_CELL).contains(&tag),
            "invalid heap tag in clone: {tag}"
        );
        let ptr = payload_to_ptr(get_payload(self.0));
        // SAFETY: every boxed non-immediate tag carries a live
        // `Rc::into_raw` pointer (the `rc_strong_cell` contract).
        unsafe {
            let strong = rc_strong_cell(ptr);
            let n = strong.get().wrapping_add(1);
            if n == 0 {
                // Refcount overflow — abort, as `Rc::clone` would.
                std::process::abort();
            }
            strong.set(n);
        }
        Value(self.0, PhantomData)
    }
}

// ── Drop ──────────────────────────────────────────────────────────

impl Drop for Value {
    #[inline(always)]
    fn drop(&mut self) {
        if !is_boxed(self.0) {
            return; // Float
        }
        let tag = get_tag(self.0);
        // Immediates: nothing to free
        if is_immediate_tag(tag) {
            return;
        }
        // Heap pointers: uniform decrement; the per-tag typed free runs
        // only when the last reference goes away (cold, out of line).
        debug_assert!(
            (TAG_INT_BIG..=TAG_MUTABLE_CELL).contains(&tag),
            "invalid heap tag in drop: {tag}"
        );
        let ptr = payload_to_ptr(get_payload(self.0));
        // SAFETY: same RcBox-header contract as `Clone`; at count 1
        // this value owns the final reference, which the typed free
        // consumes.
        unsafe {
            let strong = rc_strong_cell(ptr);
            match strong.get() {
                1 => drop_last_heap_ref(tag, ptr),
                n => strong.set(n - 1),
            }
        }
    }
}

// ── PartialEq / Eq ────────────────────────────────────────────────

thread_local! {
    /// Pairs of mutable-container allocations currently being compared
    /// structurally. Mutable arrays/cells are the only heap types with both
    /// content-based comparison and interior mutability, so they are the only
    /// place `PartialEq`/`Ord` can meet cyclic data: without this guard,
    /// comparing two distinct self-referential arrays would recurse forever.
    /// Shared between `PartialEq` and `Ord` — an equality assumption in
    /// flight is exactly the coinductive hypothesis a nested `cmp` of the
    /// same pair should answer `Equal` to (and vice versa).
    static CMP_IN_FLIGHT: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
}

/// Run `body` with the `(a, b)` allocation pair marked in-flight. A pair
/// already in flight yields `on_cycle` without descending (coinductive
/// comparison — the R7RS `equal?` answer for cyclic structures: `true` for
/// equality, `Ordering::Equal` for ordering).
fn with_cycle_guard<T>(a: usize, b: usize, on_cycle: T, body: impl FnOnce() -> T) -> T {
    let already_in_flight = CMP_IN_FLIGHT.with(|s| {
        let mut s = s.borrow_mut();
        if s.contains(&(a, b)) {
            true
        } else {
            s.push((a, b));
            false
        }
    });
    if already_in_flight {
        return on_cycle;
    }
    // Pop on every exit path (including a panicking comparator) so a stale
    // pair can never make a later, unrelated comparison lie.
    struct PopGuard;
    impl Drop for PopGuard {
        fn drop(&mut self) {
            CMP_IN_FLIGHT.with(|s| {
                s.borrow_mut().pop();
            });
        }
    }
    let _guard = PopGuard;
    body()
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        // Fast path: identical bits
        if self.0 == other.0 {
            // For floats, NaN != NaN per IEEE, but our canonical NaN is unique,
            // so identical bits means equal for all types.
            // Exception: need to handle -0.0 == +0.0
            if !is_boxed(self.0) {
                let f = f64::from_bits(self.0);
                // NaN check: if both are canonical NaN (same bits), we say not equal
                if f.is_nan() {
                    return false;
                }
                return true;
            }
            return true;
        }
        // Different bits: could still be equal for heap types or -0.0/+0.0
        match (self.view_ref(), other.view_ref()) {
            (ValueViewRef::Nil, ValueViewRef::Nil) => true,
            (ValueViewRef::Bool(a), ValueViewRef::Bool(b)) => a == b,
            (ValueViewRef::Int(a), ValueViewRef::Int(b)) => a == b,
            (ValueViewRef::BigInt(a), ValueViewRef::BigInt(b)) => a == b,
            (ValueViewRef::Rational(a), ValueViewRef::Rational(b)) => a == b,
            (ValueViewRef::Complex(a), ValueViewRef::Complex(b)) => a.re == b.re && a.im == b.im,
            (ValueViewRef::Float(a), ValueViewRef::Float(b)) => a == b,
            (ValueViewRef::String(a), ValueViewRef::String(b)) => a == b,
            (ValueViewRef::Symbol(a), ValueViewRef::Symbol(b)) => a == b,
            (ValueViewRef::Keyword(a), ValueViewRef::Keyword(b)) => a == b,
            (ValueViewRef::Char(a), ValueViewRef::Char(b)) => a == b,
            (ValueViewRef::List(a), ValueViewRef::List(b)) => a == b,
            (ValueViewRef::Vector(a), ValueViewRef::Vector(b)) => a == b,
            (ValueViewRef::Map(a), ValueViewRef::Map(b)) => a == b,
            (ValueViewRef::HashMap(a), ValueViewRef::HashMap(b)) => a == b,
            (ValueViewRef::Record(a), ValueViewRef::Record(b)) => {
                a.type_id == b.type_id && a.fields == b.fields
            }
            (ValueViewRef::Bytevector(a), ValueViewRef::Bytevector(b)) => a == b,
            (ValueViewRef::F64Array(a), ValueViewRef::F64Array(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(x, y)| x.to_bits() == y.to_bits())
            }
            (ValueViewRef::I64Array(a), ValueViewRef::I64Array(b)) => a == b,
            (ValueViewRef::Stream(a), ValueViewRef::Stream(b)) => std::ptr::eq(a, b),
            (ValueViewRef::AsyncPromise(a), ValueViewRef::AsyncPromise(b)) => std::ptr::eq(a, b),
            (ValueViewRef::Channel(a), ValueViewRef::Channel(b)) => std::ptr::eq(a, b),
            // Content equality (identity is the bits fast path above). The
            // guard keeps self-referential arrays/cells from recursing
            // forever; an unavailable borrow (contents mid-mutation) is not
            // observably equal, so it compares false.
            (ValueViewRef::MutableArray(a), ValueViewRef::MutableArray(b)) => with_cycle_guard(
                a as *const MutableArray as usize,
                b as *const MutableArray as usize,
                true,
                || match (a.items.try_borrow(), b.items.try_borrow()) {
                    (Ok(x), Ok(y)) => *x == *y,
                    _ => false,
                },
            ),
            (ValueViewRef::MutableCell(a), ValueViewRef::MutableCell(b)) => with_cycle_guard(
                a as *const MutableCell as usize,
                b as *const MutableCell as usize,
                true,
                || match (a.value.try_borrow(), b.value.try_borrow()) {
                    (Ok(x), Ok(y)) => *x == *y,
                    _ => false,
                },
            ),
            _ => false,
        }
    }
}

impl Eq for Value {}

// ── Hash ──────────────────────────────────────────────────────────

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self.view_ref() {
            ValueViewRef::Nil => 0u8.hash(state),
            ValueViewRef::Bool(b) => {
                1u8.hash(state);
                b.hash(state);
            }
            ValueViewRef::Int(n) => {
                2u8.hash(state);
                n.hash(state);
            }
            ValueViewRef::BigInt(n) => {
                30u8.hash(state);
                n.hash(state);
            }
            ValueViewRef::Rational(r) => {
                31u8.hash(state);
                r.hash(state);
            }
            ValueViewRef::Complex(c) => {
                32u8.hash(state);
                c.re.hash(state);
                c.im.hash(state);
            }
            ValueViewRef::Float(f) => {
                3u8.hash(state);
                let bits = if f == 0.0 { 0u64 } else { f.to_bits() };
                bits.hash(state);
            }
            ValueViewRef::String(s) => {
                4u8.hash(state);
                s.hash(state);
            }
            ValueViewRef::Symbol(s) => {
                5u8.hash(state);
                s.hash(state);
            }
            ValueViewRef::Keyword(s) => {
                6u8.hash(state);
                s.hash(state);
            }
            ValueViewRef::Char(c) => {
                7u8.hash(state);
                c.hash(state);
            }
            ValueViewRef::List(l) => {
                8u8.hash(state);
                l.hash(state);
            }
            ValueViewRef::Vector(v) => {
                9u8.hash(state);
                v.hash(state);
            }
            ValueViewRef::Record(r) => {
                10u8.hash(state);
                r.type_id.hash(state);
                r.fields.hash(state);
            }
            ValueViewRef::Bytevector(bv) => {
                11u8.hash(state);
                bv.hash(state);
            }
            ValueViewRef::F64Array(arr) => {
                26u8.hash(state);
                for v in arr.iter() {
                    v.to_bits().hash(state);
                }
            }
            ValueViewRef::I64Array(arr) => {
                27u8.hash(state);
                arr.hash(state);
            }
            ValueViewRef::Stream(s) => {
                25u8.hash(state);
                (s as *const _ as usize).hash(state);
            }
            ValueViewRef::AsyncPromise(p) => {
                28u8.hash(state);
                (p as *const _ as usize).hash(state);
            }
            ValueViewRef::Channel(c) => {
                29u8.hash(state);
                (c as *const _ as usize).hash(state);
            }
            // Discriminant only: equality is content-based but the contents
            // can mutate, so hashing them would let a mutated key silently
            // land in the wrong bucket. A constant hash keeps the Hash/Eq
            // contract under mutation; map constructors reject these as keys
            // anyway (`is_mutable_container`).
            ValueViewRef::MutableArray(_) => 33u8.hash(state),
            ValueViewRef::MutableCell(_) => 34u8.hash(state),
            _ => {}
        }
    }
}

// ── Ord ───────────────────────────────────────────────────────────

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Value {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        fn type_order(v: &Value) -> u8 {
            match v.view_ref() {
                ValueViewRef::Nil => 0,
                ValueViewRef::Bool(_) => 1,
                ValueViewRef::Int(_) | ValueViewRef::BigInt(_) => 2,
                ValueViewRef::Float(_) => 3,
                ValueViewRef::Char(_) => 4,
                ValueViewRef::String(_) => 5,
                ValueViewRef::Symbol(_) => 6,
                ValueViewRef::Keyword(_) => 7,
                ValueViewRef::List(_) => 8,
                ValueViewRef::Vector(_) => 9,
                ValueViewRef::Map(_) => 10,
                ValueViewRef::HashMap(_) => 11,
                ValueViewRef::Record(_) => 12,
                ValueViewRef::Bytevector(_) => 13,
                ValueViewRef::F64Array(_) => 14,
                ValueViewRef::I64Array(_) => 15,
                ValueViewRef::Stream(_) => 16,
                ValueViewRef::Rational(_) => 18,
                ValueViewRef::Complex(_) => 19,
                // Distinct ranks: an array and a cell must never compare
                // Equal (Eq/Ord consistency — see the cmp arms below).
                ValueViewRef::MutableArray(_) => 20,
                ValueViewRef::MutableCell(_) => 21,
                _ => 17,
            }
        }
        match (self.view_ref(), other.view_ref()) {
            (ValueViewRef::Nil, ValueViewRef::Nil) => Ordering::Equal,
            (ValueViewRef::Bool(a), ValueViewRef::Bool(b)) => a.cmp(&b),
            (ValueViewRef::Int(a), ValueViewRef::Int(b)) => a.cmp(&b),
            (ValueViewRef::BigInt(a), ValueViewRef::BigInt(b)) => a.cmp(b),
            (ValueViewRef::Int(a), ValueViewRef::BigInt(b)) => BigInt::from(a).cmp(b),
            (ValueViewRef::BigInt(a), ValueViewRef::Int(b)) => a.cmp(&BigInt::from(b)),
            (ValueViewRef::Rational(a), ValueViewRef::Rational(b)) => a.cmp(b),
            (ValueViewRef::Complex(a), ValueViewRef::Complex(b)) => {
                a.re.cmp(&b.re).then_with(|| a.im.cmp(&b.im))
            }
            (ValueViewRef::Float(a), ValueViewRef::Float(b)) => {
                // Normalize signed zeros so -0.0 and +0.0 are the same map key:
                // Hash already collapses them and `=` treats them equal, but
                // total_cmp otherwise orders -0.0 < +0.0, silently splitting a
                // BTreeMap key. (NaN handling is unaffected.)
                let norm = |f: f64| if f == 0.0 { 0.0 } else { f };
                norm(a).total_cmp(&norm(b))
            }
            (ValueViewRef::String(a), ValueViewRef::String(b)) => a.cmp(b),
            (ValueViewRef::Symbol(a), ValueViewRef::Symbol(b)) => compare_spurs(a, b),
            (ValueViewRef::Keyword(a), ValueViewRef::Keyword(b)) => compare_spurs(a, b),
            (ValueViewRef::Char(a), ValueViewRef::Char(b)) => a.cmp(&b),
            (ValueViewRef::List(a), ValueViewRef::List(b)) => a.cmp(b),
            (ValueViewRef::Vector(a), ValueViewRef::Vector(b)) => a.cmp(b),
            (ValueViewRef::Map(a), ValueViewRef::Map(b)) => a.cmp(b),
            (ValueViewRef::HashMap(a), ValueViewRef::HashMap(b)) => {
                let mut a_entries: Vec<_> = a.iter().collect();
                let mut b_entries: Vec<_> = b.iter().collect();
                let compare_entry =
                    |(a_key, a_value): &(&Value, &Value), (b_key, b_value): &(&Value, &Value)| {
                        a_key.cmp(b_key).then_with(|| a_value.cmp(b_value))
                    };
                a_entries.sort_unstable_by(compare_entry);
                b_entries.sort_unstable_by(compare_entry);
                a_entries.cmp(&b_entries)
            }
            (ValueViewRef::Record(a), ValueViewRef::Record(b)) => a
                .type_id
                .cmp(&b.type_id)
                .then_with(|| a.fields.cmp(&b.fields)),
            (ValueViewRef::Bytevector(a), ValueViewRef::Bytevector(b)) => a.cmp(b),
            (ValueViewRef::I64Array(a), ValueViewRef::I64Array(b)) => a.cmp(b),
            (ValueViewRef::F64Array(a), ValueViewRef::F64Array(b)) => a
                .iter()
                .zip(b.iter())
                .map(|(x, y)| x.total_cmp(y))
                .find(|o| *o != std::cmp::Ordering::Equal)
                .unwrap_or_else(|| a.len().cmp(&b.len())),
            // Deep content comparison, parallel to the immutable Vector/List
            // arms and consistent with `PartialEq` (Eq/Ord agreement is what
            // keeps distinct values from aliasing as BTreeMap/BTreeSet keys).
            // An in-flight pair compares Equal — the coinductive convention
            // `PartialEq` uses — so a self-referential array cannot hang cmp.
            // Contents mid-mutation (borrow unavailable) order by allocation
            // address: a stable within-process tiebreak that, like the
            // PartialEq `false` answer, never calls two distinct live
            // mutations equal.
            (ValueViewRef::MutableArray(a), ValueViewRef::MutableArray(b)) => {
                let pa = a as *const MutableArray as usize;
                let pb = b as *const MutableArray as usize;
                with_cycle_guard(pa, pb, Ordering::Equal, || {
                    match (a.items.try_borrow(), b.items.try_borrow()) {
                        (Ok(x), Ok(y)) => (*x).cmp(&*y),
                        _ => pa.cmp(&pb),
                    }
                })
            }
            (ValueViewRef::MutableCell(a), ValueViewRef::MutableCell(b)) => {
                let pa = a as *const MutableCell as usize;
                let pb = b as *const MutableCell as usize;
                with_cycle_guard(pa, pb, Ordering::Equal, || {
                    match (a.value.try_borrow(), b.value.try_borrow()) {
                        (Ok(x), Ok(y)) => (*x).cmp(&y),
                        _ => pa.cmp(&pb),
                    }
                })
            }
            // Opaque runtime values compare equal only when they are the same
            // allocation (the raw-bits fast path above). The pointer tiebreak
            // keeps distinct closures and handles distinct ordered-map keys.
            _ => type_order(self)
                .cmp(&type_order(other))
                .then_with(|| self.0.cmp(&other.0)),
        }
    }
}

// ── Display ───────────────────────────────────────────────────────

fn truncate(s: &str, max: usize) -> String {
    let mut iter = s.chars();
    let prefix: String = iter.by_ref().take(max).collect();
    if iter.next().is_none() {
        prefix
    } else {
        format!("{prefix}...")
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Grow the stack on demand so printing a deeply nested value can't
        // overflow the OS thread stack and abort the process.
        crate::stack::maybe_grow(|| match self.view_ref() {
            ValueViewRef::Nil => write!(f, "nil"),
            ValueViewRef::Bool(true) => write!(f, "#t"),
            ValueViewRef::Bool(false) => write!(f, "#f"),
            ValueViewRef::Int(n) => write!(f, "{n}"),
            ValueViewRef::BigInt(n) => write!(f, "{n}"),
            ValueViewRef::Rational(r) => write!(f, "{}/{}", r.numer(), r.denom()),
            ValueViewRef::Complex(c) => {
                write!(f, "{}", SemaNumber::Complex(Box::new((*c).clone())))
            }
            ValueViewRef::Float(n) => crate::number::fmt_float(n, f),
            ValueViewRef::String(s) => {
                write!(f, "\"")?;
                for c in s.chars() {
                    match c {
                        '"' => write!(f, "\\\"")?,
                        '\\' => write!(f, "\\\\")?,
                        '\n' => write!(f, "\\n")?,
                        '\t' => write!(f, "\\t")?,
                        '\r' => write!(f, "\\r")?,
                        c => write!(f, "{c}")?,
                    }
                }
                write!(f, "\"")
            }
            ValueViewRef::Symbol(s) => with_resolved(s, |name| write!(f, "{name}")),
            ValueViewRef::Keyword(s) => with_resolved(s, |name| write!(f, ":{name}")),
            ValueViewRef::Char(c) => match c {
                ' ' => write!(f, "#\\space"),
                '\n' => write!(f, "#\\newline"),
                '\t' => write!(f, "#\\tab"),
                '\r' => write!(f, "#\\return"),
                '\0' => write!(f, "#\\nul"),
                _ => write!(f, "#\\{c}"),
            },
            ValueViewRef::List(items) => {
                write!(f, "(")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, " ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, ")")
            }
            ValueViewRef::Vector(items) => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, " ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, "]")
            }
            ValueViewRef::Map(map) => {
                write!(f, "{{")?;
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        write!(f, " ")?;
                    }
                    write!(f, "{k} {v}")?;
                }
                write!(f, "}}")
            }
            ValueViewRef::HashMap(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by_key(|(k1, _)| *k1);
                write!(f, "{{")?;
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        write!(f, " ")?;
                    }
                    write!(f, "{k} {v}")?;
                }
                write!(f, "}}")
            }
            ValueViewRef::Lambda(l) => {
                if let Some(name) = &l.name {
                    with_resolved(*name, |n| write!(f, "<lambda {n}>"))
                } else {
                    write!(f, "<lambda>")
                }
            }
            ValueViewRef::Macro(m) => with_resolved(m.name, |n| write!(f, "<macro {n}>")),
            ValueViewRef::NativeFn(n) => write!(f, "<native-fn {}>", n.name),
            ValueViewRef::Prompt(p) => write!(f, "<prompt {} messages>", p.messages.len()),
            ValueViewRef::Message(m) => {
                write!(f, "<message {} \"{}\">", m.role, truncate(&m.content, 40))
            }
            ValueViewRef::Conversation(c) => {
                write!(f, "<conversation {} messages>", c.messages.len())
            }
            ValueViewRef::ToolDef(t) => write!(f, "<tool {}>", t.name),
            ValueViewRef::Agent(a) => write!(f, "<agent {}>", a.name),
            ValueViewRef::Thunk(t) => {
                if t.forced.borrow().is_some() {
                    write!(f, "<promise (forced)>")
                } else {
                    write!(f, "<promise>")
                }
            }
            ValueViewRef::Record(r) => {
                with_resolved(r.type_tag, |tag| write!(f, "#<record {tag}"))?;
                for field in &r.fields {
                    write!(f, " {field}")?;
                }
                write!(f, ">")
            }
            ValueViewRef::Bytevector(bv) => {
                write!(f, "#u8(")?;
                for (i, byte) in bv.iter().enumerate() {
                    if i > 0 {
                        write!(f, " ")?;
                    }
                    write!(f, "{byte}")?;
                }
                write!(f, ")")
            }
            ValueViewRef::F64Array(arr) => {
                write!(f, "#f64(")?;
                for (i, v) in arr.iter().enumerate() {
                    if i > 0 {
                        write!(f, " ")?;
                    }
                    write!(f, "{v}")?;
                }
                write!(f, ")")
            }
            ValueViewRef::I64Array(arr) => {
                write!(f, "#i64(")?;
                for (i, v) in arr.iter().enumerate() {
                    if i > 0 {
                        write!(f, " ")?;
                    }
                    write!(f, "{v}")?;
                }
                write!(f, ")")
            }
            ValueViewRef::MultiMethod(m) => {
                with_resolved(m.name, |n| write!(f, "<multimethod {n}>"))
            }
            ValueViewRef::Stream(s) => write!(f, "<stream:{}>", s.stream_type()),
            ValueViewRef::AsyncPromise(_) => write!(f, "<async-promise>"),
            ValueViewRef::Channel(_) => write!(f, "<channel>"),
            // Length/opaque only: a mutable array or cell can contain itself,
            // so printing contents could recurse forever. Freeze with
            // `mutable-array/->vector` (or `mutable-cell/get`) to inspect.
            ValueViewRef::MutableArray(a) => match a.items.try_borrow() {
                Ok(items) => write!(f, "<mutable-array {}>", items.len()),
                Err(_) => write!(f, "<mutable-array (borrowed)>"),
            },
            ValueViewRef::MutableCell(_) => write!(f, "<mutable-cell>"),
        })
    }
}

// ── Pretty-print ──────────────────────────────────────────────────

/// Pretty-print a value with line breaks and indentation when the compact
/// representation exceeds `max_width` columns.  Small values that fit in
/// one line are returned in the normal compact format.
pub fn pretty_print(value: &Value, max_width: usize) -> String {
    let mut buf = String::new();
    pp_value(value, 0, max_width, &mut buf);
    buf
}

/// Render `value` into `buf` at the given `indent` level.  If the compact
/// form fits in `max_width - indent` columns we use it; otherwise we break
/// the container across multiple lines.
fn pp_value(value: &Value, indent: usize, max_width: usize, buf: &mut String) {
    let compact = format!("{value}");
    let remaining = max_width.saturating_sub(indent);
    if compact.len() <= remaining {
        buf.push_str(&compact);
        return;
    }

    // Grow the stack on demand so pretty-printing a deeply nested value can't
    // overflow the OS thread stack and abort the process.
    crate::stack::maybe_grow(|| match value.view_ref() {
        ValueViewRef::List(items) => {
            pp_seq(items.iter(), '(', ')', indent, max_width, buf);
        }
        ValueViewRef::Vector(items) => {
            pp_seq(items.iter(), '[', ']', indent, max_width, buf);
        }
        ValueViewRef::Map(map) => {
            pp_map(
                map.iter().map(|(k, v)| (k.clone(), v.clone())),
                indent,
                max_width,
                buf,
            );
        }
        ValueViewRef::HashMap(map) => {
            let mut entries: Vec<_> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            entries.sort_by(|(k1, _), (k2, _)| k1.cmp(k2));
            pp_map(entries.into_iter(), indent, max_width, buf);
        }
        _ => buf.push_str(&compact),
    })
}

/// Pretty-print a list or vector.
fn pp_seq<'a>(
    items: impl Iterator<Item = &'a Value>,
    open: char,
    close: char,
    indent: usize,
    max_width: usize,
    buf: &mut String,
) {
    buf.push(open);
    let child_indent = indent + 1;
    let pad = " ".repeat(child_indent);
    for (i, item) in items.enumerate() {
        if i > 0 {
            buf.push('\n');
            buf.push_str(&pad);
        }
        pp_value(item, child_indent, max_width, buf);
    }
    buf.push(close);
}

/// Pretty-print a map (BTreeMap or HashMap).
fn pp_map(
    entries: impl Iterator<Item = (Value, Value)>,
    indent: usize,
    max_width: usize,
    buf: &mut String,
) {
    buf.push('{');
    let child_indent = indent + 1;
    let pad = " ".repeat(child_indent);
    for (i, (k, v)) in entries.enumerate() {
        if i > 0 {
            buf.push('\n');
            buf.push_str(&pad);
        }
        // Key is always compact
        let key_str = format!("{k}");
        buf.push_str(&key_str);

        // Check if the value fits inline after the key
        let inline_indent = child_indent + key_str.len() + 1;
        let compact_val = format!("{v}");
        let remaining = max_width.saturating_sub(inline_indent);

        if compact_val.len() <= remaining {
            // Fits inline
            buf.push(' ');
            buf.push_str(&compact_val);
        } else if is_compound(&v) {
            // Complex value: break to next line indented 2 from key
            let nested_indent = child_indent + 2;
            let nested_pad = " ".repeat(nested_indent);
            buf.push('\n');
            buf.push_str(&nested_pad);
            pp_value(&v, nested_indent, max_width, buf);
        } else {
            // Simple value that's just long: keep inline
            buf.push(' ');
            buf.push_str(&compact_val);
        }
    }
    buf.push('}');
}

/// Check whether a value is a compound container (list, vector, map, hashmap).
fn is_compound(value: &Value) -> bool {
    matches!(
        value.view(),
        ValueView::List(_) | ValueView::Vector(_) | ValueView::Map(_) | ValueView::HashMap(_)
    )
}

// ── Debug ─────────────────────────────────────────────────────────

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.view() {
            ValueView::Nil => write!(f, "Nil"),
            ValueView::Bool(b) => write!(f, "Bool({b})"),
            ValueView::Int(n) => write!(f, "Int({n})"),
            ValueView::BigInt(n) => write!(f, "Int({n})"),
            ValueView::Rational(r) => write!(f, "Rational({}/{})", r.numer(), r.denom()),
            ValueView::Complex(c) => write!(
                f,
                "Complex({})",
                SemaNumber::Complex(Box::new((*c).clone()))
            ),
            ValueView::Float(n) => write!(f, "Float({n})"),
            ValueView::String(s) => write!(f, "String({:?})", &**s),
            ValueView::Symbol(s) => write!(f, "Symbol({})", resolve(s)),
            ValueView::Keyword(s) => write!(f, "Keyword({})", resolve(s)),
            ValueView::Char(c) => write!(f, "Char({c:?})"),
            ValueView::List(items) => write!(f, "List({items:?})"),
            ValueView::Vector(items) => write!(f, "Vector({items:?})"),
            ValueView::Map(map) => write!(f, "Map({map:?})"),
            ValueView::HashMap(map) => write!(f, "HashMap({map:?})"),
            ValueView::Lambda(l) => write!(f, "{l:?}"),
            ValueView::Macro(m) => write!(f, "{m:?}"),
            ValueView::NativeFn(n) => write!(f, "{n:?}"),
            ValueView::Prompt(p) => write!(f, "{p:?}"),
            ValueView::Message(m) => write!(f, "{m:?}"),
            ValueView::Conversation(c) => write!(f, "{c:?}"),
            ValueView::ToolDef(t) => write!(f, "{t:?}"),
            ValueView::Agent(a) => write!(f, "{a:?}"),
            ValueView::Thunk(t) => write!(f, "{t:?}"),
            ValueView::Record(r) => write!(f, "{r:?}"),
            ValueView::Bytevector(bv) => write!(f, "Bytevector({bv:?})"),
            ValueView::F64Array(arr) => write!(f, "F64Array({arr:?})"),
            ValueView::I64Array(arr) => write!(f, "I64Array({arr:?})"),
            ValueView::MultiMethod(m) => write!(f, "{m:?}"),
            ValueView::Stream(s) => write!(f, "Stream({:?})", s.stream_type()),
            ValueView::AsyncPromise(p) => write!(f, "{p:?}"),
            ValueView::Channel(c) => write!(f, "{c:?}"),
            ValueView::MutableArray(a) => write!(f, "{a:?}"),
            ValueView::MutableCell(c) => write!(f, "{c:?}"),
        }
    }
}

// ── Env ───────────────────────────────────────────────────────────

/// A Sema environment: a chain of scopes with bindings.
#[derive(Debug, Clone)]
pub struct Env {
    pub bindings: Rc<RefCell<SpurMap<Spur, Value>>>,
    pub parent: Option<Rc<Env>>,
    /// Monotonic mutation counter the VM's inline global cache is keyed on.
    /// Held behind an `Rc` so it travels *with* `bindings`: every `Env` handle
    /// cloned from this one shares this same cell. A mutation through any handle
    /// (a `set!` on a `load`ed unit's per-form-VM clone, a different frame's
    /// home-globals handle) is therefore observed by a cache entry keyed on any
    /// other handle to the same bindings — a fresh cell per clone would let a
    /// recursive reader keep serving a value its own handle's `set!` never bumped
    /// (issue #82). A distinct bindings map (`new`/`with_parent`) still gets its
    /// own cell, since it is a genuinely independent scope.
    pub version: Rc<Cell<u64>>,
}

impl Env {
    pub fn new() -> Self {
        Env {
            bindings: Rc::new(RefCell::new(SpurMap::new())),
            parent: None,
            version: Rc::new(Cell::new(0)),
        }
    }

    pub fn with_parent(parent: Rc<Env>) -> Self {
        Env {
            bindings: Rc::new(RefCell::new(SpurMap::new())),
            parent: Some(parent),
            version: Rc::new(Cell::new(0)),
        }
    }

    /// Bump the version counter shared by every handle to this scope's bindings.
    /// The VM's inline global cache is keyed on it, so bumping after any mutation
    /// makes every VM observing this scope (through any clone) re-read instead of
    /// serving a stale cached value.
    pub fn bump_version(&self) {
        self.version.set(self.version.get().wrapping_add(1));
    }

    pub fn get(&self, name: Spur) -> Option<Value> {
        if let Some(val) = self.bindings.borrow().get(&name) {
            Some(val.clone())
        } else if let Some(parent) = &self.parent {
            parent.get(name)
        } else {
            None
        }
    }

    pub fn get_str(&self, name: &str) -> Option<Value> {
        self.get(intern(name))
    }

    pub fn set(&self, name: Spur, val: Value) {
        self.bindings.borrow_mut().insert(name, val);
        self.bump_version();
    }

    pub fn set_str(&self, name: &str, val: Value) {
        self.set(intern(name), val);
    }

    /// Update a binding that already exists in the current scope.
    pub fn update(&self, name: Spur, val: Value) {
        let mut bindings = self.bindings.borrow_mut();
        if let Some(entry) = bindings.get_mut(&name) {
            *entry = val;
        } else {
            bindings.insert(name, val);
        }
        drop(bindings);
        self.bump_version();
    }

    /// Remove and return a binding from the current scope only.
    pub fn take(&self, name: Spur) -> Option<Value> {
        let result = self.bindings.borrow_mut().remove(&name);
        if result.is_some() {
            self.bump_version();
        }
        result
    }

    /// Remove and return a binding from any scope in the parent chain.
    pub fn take_anywhere(&self, name: Spur) -> Option<Value> {
        if let Some(val) = self.bindings.borrow_mut().remove(&name) {
            self.bump_version();
            Some(val)
        } else if let Some(parent) = &self.parent {
            parent.take_anywhere(name)
        } else {
            None
        }
    }

    /// Set a variable in the scope where it's defined (for set!).
    pub fn set_existing(&self, name: Spur, val: Value) -> bool {
        let mut bindings = self.bindings.borrow_mut();
        if let Some(entry) = bindings.get_mut(&name) {
            *entry = val;
            drop(bindings);
            self.bump_version();
            true
        } else {
            drop(bindings);
            if let Some(parent) = &self.parent {
                parent.set_existing(name, val)
            } else {
                false
            }
        }
    }

    /// Collect all bound variable names across all scopes (for suggestions).
    pub fn all_names(&self) -> Vec<Spur> {
        let mut names: Vec<Spur> = self.bindings.borrow().keys().copied().collect();
        if let Some(parent) = &self.parent {
            names.extend(parent.all_names());
        }
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Iterate over bindings in the current scope only (not parent scopes).
    pub fn iter_bindings(&self, mut f: impl FnMut(Spur, &Value)) {
        let bindings = self.bindings.borrow();
        for (&spur, value) in bindings.iter() {
            f(spur, value);
        }
    }

    /// Get a binding from the current scope only (not parent scopes).
    pub fn get_local(&self, name: Spur) -> Option<Value> {
        self.bindings.borrow().get(&name).cloned()
    }

    /// Replace all bindings in the current scope with the given iterator.
    /// Used for bulk restore (e.g., undo/rollback).
    pub fn replace_bindings(&self, new_bindings: impl IntoIterator<Item = (Spur, Value)>) {
        let mut bindings = self.bindings.borrow_mut();
        bindings.clear();
        for (spur, value) in new_bindings {
            bindings.insert(spur, value);
        }
        drop(bindings);
        self.bump_version();
    }
}

impl Default for Env {
    fn default() -> Self {
        Self::new()
    }
}

// ── Tests ─────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::approx_constant)]
mod tests {
    use super::*;

    static_assertions::assert_not_impl_any!(Value: Send, Sync);
    static_assertions::assert_not_impl_any!(SemaError: Send, Sync);

    #[test]
    fn test_size_of_value() {
        assert_eq!(std::mem::size_of::<Value>(), 8);
        assert_eq!(std::mem::align_of::<Value>(), std::mem::align_of::<u64>());
    }

    #[test]
    fn keyword_and_symbol_names_can_be_transferred_between_threads() {
        let (keyword_name, symbol_name) = std::thread::spawn(|| {
            let keyword = Value::keyword("worker-status");
            let symbol = Value::symbol("worker-result");
            (keyword.as_keyword().unwrap(), symbol.as_symbol().unwrap())
        })
        .join()
        .unwrap();

        let keyword = Value::keyword(&keyword_name);
        let symbol = Value::symbol(&symbol_name);
        assert_eq!(keyword.to_string(), ":worker-status");
        assert_eq!(symbol.to_string(), "worker-result");
        assert_eq!(keyword, Value::keyword("worker-status"));
        assert_eq!(symbol, Value::symbol("worker-result"));
    }

    #[test]
    fn rc_header_matches_std_layout() {
        // The uniform clone/drop fast path reads the strong count at
        // `payload_ptr - RC_HEADER`; pin that offset against a real `Rc` so a
        // std `RcBox` layout change fails loudly instead of corrupting memory.
        let rc = Rc::new(String::from("layout probe"));
        let extra = Rc::clone(&rc);
        let raw = Rc::into_raw(rc);
        unsafe {
            assert_eq!(rc_strong_cell(raw as *const u8).get(), 2);
            drop(Rc::from_raw(raw));
        }
        drop(extra);
    }

    #[test]
    fn drop_mixed_shallow_and_deep_nesting_does_not_double_free_or_leak() {
        // A shape that crosses `DROP_DIRECT_RECURSION_BUDGET` (64) well
        // before reaching a splice: a 5000-deep nested-list spine (far past
        // the budget, forcing the worklist-spill fallback) with a map
        // spliced into its middle that itself holds a 100-deep nested list.
        // By the depth the map is reached, the outer spine has already
        // spilled to the worklist, so the map and its inner list are freed
        // by `free_heap_payload` draining the worklist — pushing children
        // directly rather than recursing — never re-entering the direct
        // recursive path (`free_heap_value`'s depth-tracked branch). Two leaf
        // strings are wrapped in `Rc` so their weak counts pin "freed exactly
        // once" — a double-free would abort or corrupt the allocator before
        // this assertion runs, and a leak would leave the strong count above
        // zero.
        fn deep_list(depth: usize, leaf: Value) -> Value {
            let mut v = leaf;
            for _ in 0..depth {
                v = Value::list(vec![v]);
            }
            v
        }

        let shallow_leaf = Rc::new(String::from("shallow leaf"));
        let deep_leaf = Rc::new(String::from("deep leaf"));
        let shallow_weak = Rc::downgrade(&shallow_leaf);
        let deep_weak = Rc::downgrade(&deep_leaf);

        let shallow_value = Value::string_from_rc(shallow_leaf);
        let deep_value = Value::string_from_rc(deep_leaf);

        // 100-deep list (past the budget on its own) nested inside a map.
        let inner_deep_list = deep_list(100, deep_value);
        let mut inner_map = BTreeMap::new();
        inner_map.insert(Value::keyword("payload"), inner_deep_list);
        let map_value = Value::map(inner_map);

        // Splice the map into the middle of a 5000-deep spine (2500 levels
        // on either side, each well past the budget).
        let below = deep_list(2500, map_value);
        let spine_bottom = Value::list(vec![shallow_value, below]);
        let full = deep_list(2500, spine_bottom);

        drop(full);

        assert_eq!(
            shallow_weak.strong_count(),
            0,
            "shallow leaf freed exactly once"
        );
        assert_eq!(deep_weak.strong_count(), 0, "deep leaf freed exactly once");
    }

    #[test]
    fn test_spur_bits_round_trip() {
        // spur_to_bits / bits_to_spur must be exact inverses for freshly interned
        // keys, and a NaN-boxed symbol/keyword must round-trip to the same Spur.
        for s in ["x", "map", "string->symbol", "a-very-long-symbol-name", "λ"] {
            let spur = intern(s);
            assert_eq!(
                bits_to_spur(spur_to_bits(spur)),
                spur,
                "raw round-trip for {s:?}"
            );

            let sym = Value::symbol_from_spur(spur);
            assert_eq!(sym.as_symbol_spur(), Some(spur), "symbol Value for {s:?}");
            assert_eq!(resolve(spur), s);

            let kw = Value::keyword_from_spur(spur);
            assert_eq!(kw.as_keyword_spur(), Some(spur), "keyword Value for {s:?}");
        }
    }

    #[test]
    fn as_index_rejects_negative() {
        let e = Value::int(-1).as_index("test").unwrap_err();
        assert!(
            matches!(e.inner(), SemaError::Eval(_)),
            "expected Eval error, got {e:?}"
        );
        assert!(e.to_string().contains("test"));
    }

    #[test]
    fn as_index_accepts_non_negative() {
        assert_eq!(Value::int(0).as_index("test").unwrap(), 0);
        assert_eq!(Value::int(5).as_index("test").unwrap(), 5);
    }

    #[test]
    fn as_index_rejects_non_int() {
        assert!(Value::string("x").as_index("test").is_err());
    }

    #[test]
    fn test_nil() {
        let v = Value::nil();
        assert!(v.is_nil());
        assert!(!v.is_truthy());
        assert_eq!(v.type_name(), "nil");
        assert_eq!(format!("{v}"), "nil");
    }

    #[test]
    fn test_bool() {
        let t = Value::bool(true);
        let f = Value::bool(false);
        assert!(t.is_truthy());
        assert!(!f.is_truthy());
        assert_eq!(t.as_bool(), Some(true));
        assert_eq!(f.as_bool(), Some(false));
        assert_eq!(format!("{t}"), "#t");
        assert_eq!(format!("{f}"), "#f");
    }

    #[test]
    fn test_small_int() {
        let v = Value::int(42);
        assert_eq!(v.as_int(), Some(42));
        assert_eq!(v.type_name(), "int");
        assert_eq!(format!("{v}"), "42");

        let neg = Value::int(-100);
        assert_eq!(neg.as_int(), Some(-100));
        assert_eq!(format!("{neg}"), "-100");

        let zero = Value::int(0);
        assert_eq!(zero.as_int(), Some(0));
    }

    #[test]
    fn test_small_int_boundaries() {
        let max = Value::int(SMALL_INT_MAX);
        assert_eq!(max.as_int(), Some(SMALL_INT_MAX));

        let min = Value::int(SMALL_INT_MIN);
        assert_eq!(min.as_int(), Some(SMALL_INT_MIN));
    }

    #[test]
    fn test_big_int() {
        let big = Value::int(i64::MAX);
        assert_eq!(big.as_int(), Some(i64::MAX));
        assert_eq!(big.type_name(), "int");

        let big_neg = Value::int(i64::MIN);
        assert_eq!(big_neg.as_int(), Some(i64::MIN));

        // Just outside small range
        let just_over = Value::int(SMALL_INT_MAX + 1);
        assert_eq!(just_over.as_int(), Some(SMALL_INT_MAX + 1));
    }

    #[test]
    fn test_float() {
        let v = Value::float(3.14);
        assert_eq!(v.as_float(), Some(3.14));
        assert_eq!(v.type_name(), "float");

        let neg = Value::float(-0.5);
        assert_eq!(neg.as_float(), Some(-0.5));

        let inf = Value::float(f64::INFINITY);
        assert_eq!(inf.as_float(), Some(f64::INFINITY));

        let neg_inf = Value::float(f64::NEG_INFINITY);
        assert_eq!(neg_inf.as_float(), Some(f64::NEG_INFINITY));
    }

    #[test]
    fn test_float_nan() {
        let nan = Value::float(f64::NAN);
        let f = nan.as_float().unwrap();
        assert!(f.is_nan());
    }

    #[test]
    fn test_string() {
        let v = Value::string("hello");
        assert_eq!(v.as_str(), Some("hello"));
        assert_eq!(v.type_name(), "string");
        assert_eq!(format!("{v}"), "\"hello\"");
    }

    #[test]
    fn test_symbol() {
        let v = Value::symbol("foo");
        assert!(v.as_symbol_spur().is_some());
        assert_eq!(v.as_symbol(), Some("foo".to_string()));
        assert_eq!(v.type_name(), "symbol");
        assert_eq!(format!("{v}"), "foo");
    }

    #[test]
    fn test_keyword() {
        let v = Value::keyword("bar");
        assert!(v.as_keyword_spur().is_some());
        assert_eq!(v.as_keyword(), Some("bar".to_string()));
        assert_eq!(v.type_name(), "keyword");
        assert_eq!(format!("{v}"), ":bar");
    }

    #[test]
    fn test_char() {
        let v = Value::char('λ');
        assert_eq!(v.as_char(), Some('λ'));
        assert_eq!(v.type_name(), "char");
    }

    #[test]
    fn test_list() {
        let v = Value::list(vec![Value::int(1), Value::int(2), Value::int(3)]);
        assert_eq!(v.as_list().unwrap().len(), 3);
        assert_eq!(v.type_name(), "list");
        assert_eq!(format!("{v}"), "(1 2 3)");
    }

    #[test]
    fn test_clone_immediate() {
        let v = Value::int(42);
        let v2 = v.clone();
        assert_eq!(v.as_int(), v2.as_int());
    }

    #[test]
    fn test_clone_heap() {
        let v = Value::string("hello");
        let v2 = v.clone();
        assert_eq!(v.as_str(), v2.as_str());
        // Both should work after clone
        assert_eq!(format!("{v}"), format!("{v2}"));
    }

    #[test]
    fn test_equality() {
        assert_eq!(Value::int(42), Value::int(42));
        assert_ne!(Value::int(42), Value::int(43));
        assert_eq!(Value::nil(), Value::nil());
        assert_eq!(Value::bool(true), Value::bool(true));
        assert_ne!(Value::bool(true), Value::bool(false));
        assert_eq!(Value::string("a"), Value::string("a"));
        assert_ne!(Value::string("a"), Value::string("b"));
        assert_eq!(Value::symbol("x"), Value::symbol("x"));
    }

    #[test]
    fn record_field_names_do_not_affect_language_semantics() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let a = Value::record(Record {
            type_id: 1,
            type_tag: intern("point"),
            field_names: vec![intern("x"), intern("y")],
            fields: vec![Value::int(1), Value::int(2)],
        });
        let b = Value::record(Record {
            type_id: 1,
            type_tag: intern("renamed-point"),
            field_names: vec![intern("left"), intern("top")],
            fields: vec![Value::int(1), Value::int(2)],
        });

        assert_eq!(a, b);
        assert_eq!(a.cmp(&b), std::cmp::Ordering::Equal);
        assert_eq!(format!("{a}"), "#<record point 1 2>");
        assert_eq!(format!("{b}"), "#<record renamed-point 1 2>");

        let mut a_hasher = DefaultHasher::new();
        a.hash(&mut a_hasher);
        let mut b_hasher = DefaultHasher::new();
        b.hash(&mut b_hasher);
        assert_eq!(a_hasher.finish(), b_hasher.finish());
    }

    #[test]
    fn test_big_int_equality() {
        assert_eq!(Value::int(i64::MAX), Value::int(i64::MAX));
        assert_ne!(Value::int(i64::MAX), Value::int(i64::MIN));
    }

    #[test]
    fn test_view_pattern_matching() {
        let v = Value::int(42);
        match v.view() {
            ValueView::Int(n) => assert_eq!(n, 42),
            _ => panic!("expected int"),
        }

        let v = Value::string("hello");
        match v.view() {
            ValueView::String(s) => assert_eq!(&**s, "hello"),
            _ => panic!("expected string"),
        }
    }

    #[test]
    fn test_env() {
        let env = Env::new();
        env.set_str("x", Value::int(42));
        assert_eq!(env.get_str("x"), Some(Value::int(42)));
    }

    #[test]
    fn test_native_fn_simple() {
        let f = NativeFn::simple("add1", |args| Ok(args[0].clone()));
        let ctx = EvalContext::new();
        assert!((f.func)(&ctx, &[Value::int(42)]).is_ok());
    }

    #[test]
    fn test_native_fn_with_ctx() {
        let f = NativeFn::with_ctx("get-depth", |ctx, _args| {
            Ok(Value::int(ctx.eval_depth.get() as i64))
        });
        let ctx = EvalContext::new();
        assert_eq!((f.func)(&ctx, &[]).unwrap(), Value::int(0));
    }

    #[test]
    fn test_drop_doesnt_leak() {
        // Create and drop many heap values to check for leaks
        for _ in 0..10000 {
            let _ = Value::string("test");
            let _ = Value::list(vec![Value::int(1), Value::int(2)]);
            let _ = Value::int(i64::MAX); // big int
        }
    }

    #[test]
    fn test_is_truthy() {
        assert!(!Value::nil().is_truthy());
        assert!(!Value::bool(false).is_truthy());
        assert!(Value::bool(true).is_truthy());
        assert!(Value::int(0).is_truthy());
        assert!(Value::int(1).is_truthy());
        assert!(Value::string("").is_truthy());
        assert!(Value::list(vec![]).is_truthy());
    }

    #[test]
    fn test_as_float_from_int() {
        assert_eq!(Value::int(42).as_float(), Some(42.0));
        assert_eq!(Value::float(3.14).as_float(), Some(3.14));
    }

    #[test]
    fn test_next_gensym_unique() {
        let a = next_gensym("x");
        let b = next_gensym("x");
        let c = next_gensym("y");
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(b, c);
        assert!(a.starts_with("x__"));
        assert!(b.starts_with("x__"));
        assert!(c.starts_with("y__"));
    }

    #[test]
    fn test_next_gensym_counter_does_not_panic_near_max() {
        // Set counter near u64::MAX and verify no panic on wrapping
        GENSYM_COUNTER.with(|c| c.set(u64::MAX - 1));
        let a = next_gensym("z");
        assert!(a.contains(&(u64::MAX - 1).to_string()));
        // This would panic with `val + 1` instead of wrapping_add
        let b = next_gensym("z");
        assert!(b.contains(&u64::MAX.to_string()));
        // Wraps to 0
        let c = next_gensym("z");
        assert!(c.contains("__0"));
    }

    // ── StreamBox tests ──────────────────────────────────────────────

    #[derive(Debug)]
    struct TestStream {
        data: RefCell<Vec<u8>>,
        readable: bool,
        writable: bool,
    }

    impl TestStream {
        fn new(readable: bool, writable: bool) -> Self {
            TestStream {
                data: RefCell::new(Vec::new()),
                readable,
                writable,
            }
        }
    }

    impl SemaStream for TestStream {
        fn read(&self, buf: &mut [u8]) -> Result<usize, SemaError> {
            let mut data = self.data.borrow_mut();
            let n = buf.len().min(data.len());
            buf[..n].copy_from_slice(&data[..n]);
            data.drain(..n);
            Ok(n)
        }

        fn write(&self, data: &[u8]) -> Result<usize, SemaError> {
            self.data.borrow_mut().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&self) -> Result<(), SemaError> {
            Ok(())
        }

        fn close(&self) -> Result<(), SemaError> {
            Ok(())
        }

        fn available(&self) -> Result<bool, SemaError> {
            Ok(!self.data.borrow().is_empty())
        }

        fn is_readable(&self) -> bool {
            self.readable
        }

        fn is_writable(&self) -> bool {
            self.writable
        }

        fn stream_type(&self) -> &'static str {
            "test"
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[test]
    fn streambox_read_writes_data() {
        let sb = StreamBox::new(TestStream::new(true, true));
        sb.write(b"hello").unwrap();
        let mut buf = [0u8; 5];
        let n = sb.read(&mut buf).unwrap();
        assert_eq!(n, 5);
        assert_eq!(&buf, b"hello");
    }

    #[test]
    fn streambox_close_prevents_read() {
        let sb = StreamBox::new(TestStream::new(true, true));
        sb.close().unwrap();
        let mut buf = [0u8; 5];
        let err = sb.read(&mut buf).unwrap_err();
        assert!(err.to_string().contains("closed"));
    }

    #[test]
    fn streambox_close_prevents_write() {
        let sb = StreamBox::new(TestStream::new(true, true));
        sb.close().unwrap();
        let err = sb.write(b"data").unwrap_err();
        assert!(err.to_string().contains("closed"));
    }

    #[test]
    fn streambox_close_prevents_flush() {
        let sb = StreamBox::new(TestStream::new(true, true));
        sb.close().unwrap();
        let err = sb.flush().unwrap_err();
        assert!(err.to_string().contains("closed"));
    }

    #[test]
    fn streambox_double_close_is_noop() {
        let sb = StreamBox::new(TestStream::new(true, true));
        sb.close().unwrap();
        sb.close().unwrap(); // second close should be Ok
    }

    #[test]
    fn streambox_is_closed() {
        let sb = StreamBox::new(TestStream::new(true, true));
        assert!(!sb.is_closed());
        sb.close().unwrap();
        assert!(sb.is_closed());
    }

    #[test]
    fn streambox_is_readable() {
        let sb = StreamBox::new(TestStream::new(true, false));
        assert!(sb.is_readable());
        sb.close().unwrap();
        assert!(!sb.is_readable());
    }

    #[test]
    fn streambox_is_writable() {
        let sb = StreamBox::new(TestStream::new(false, true));
        assert!(sb.is_writable());
        sb.close().unwrap();
        assert!(!sb.is_writable());
    }

    #[test]
    fn streambox_available_when_closed() {
        let sb = StreamBox::new(TestStream::new(true, true));
        sb.close().unwrap();
        assert!(!sb.available().unwrap());
    }

    #[test]
    fn streambox_stream_type() {
        let sb = StreamBox::new(TestStream::new(true, true));
        assert_eq!(sb.stream_type(), "test");
    }

    #[test]
    fn bigint_roundtrip_and_normalize() {
        use num_bigint::BigInt;
        use std::str::FromStr;
        // A value beyond i64 stays a bignum and prints exactly.
        let big = BigInt::from_str("170141183460469231731687303715884105728").unwrap();
        let v = Value::from_bigint(big.clone());
        assert!(v.is_bigint());
        assert_eq!(v.to_string(), "170141183460469231731687303715884105728");
        assert_eq!(v.type_name(), "int");
        assert_eq!(v.as_int(), None); // does not fit i64
        assert_eq!(v.as_bigint(), Some(big));
        // A bignum that fits i64 normalizes back to a fixnum.
        let small = Value::from_bigint(BigInt::from(42));
        assert!(!small.is_bigint());
        assert_eq!(small.as_int(), Some(42));
        // Clone/Drop refcount safety.
        let v2 = v.clone();
        assert_eq!(v, v2);
    }

    #[test]
    fn rational_roundtrip_and_normalize() {
        use num_bigint::BigInt;
        use num_rational::BigRational;
        use num_traits::One;
        let third = Value::rational(BigRational::new(BigInt::one(), BigInt::from(3)));
        assert!(third.is_rational());
        assert_eq!(third.to_string(), "1/3");
        assert_eq!(third.type_name(), "rational");
        // 6/3 normalizes to the integer 2
        let two = Value::rational(BigRational::new(BigInt::from(6), BigInt::from(3)));
        assert!(!two.is_rational());
        assert_eq!(two.as_int(), Some(2));
        assert_eq!(third.clone(), third);
    }

    #[test]
    fn complex_roundtrip_and_normalize() {
        use crate::number::SemaNumber;
        let n = |v: i64| SemaNumber::from_i64(v);
        let c = Value::complex(n(3), n(4));
        assert!(c.is_complex());
        assert_eq!(c.to_string(), "3+4i");
        assert_eq!(c.type_name(), "complex");
        let comp = c.as_complex().unwrap();
        assert_eq!(comp.re, n(3));
        assert_eq!(comp.im, n(4));
        // Structural equality/clone/drop refcount safety.
        let c2 = c.clone();
        assert_eq!(c, c2);
        // Exact-zero imaginary part normalizes down to the real part alone.
        let real = Value::complex(n(5), n(0));
        assert!(!real.is_complex());
        assert_eq!(real.as_int(), Some(5));
    }
}
